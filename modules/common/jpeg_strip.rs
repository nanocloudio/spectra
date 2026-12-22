//! Strip JPEG decoder: a pure, streaming, allocation-free core that never
//! holds a frame.
//!
//! Implemented in-tree from ITU-T T.81 (cited `[T.81 x]`) and T.871 JFIF
//! (`[T.871 x]`); no decoder source consulted. It is the derivative builder
//! of Truffle RFC 0010 §5.5: it turns a camera JPEG of any size into a picture
//! at a presenter's extent, a row at a time, in a few tens of kilobytes.
//!
//! # Shape
//!
//! The caller owns the per-picture memory. It hands [`JpegStrip::feed`] input
//! bytes in any split it likes, and gets back how many it took and one
//! [`Event`]. [`Event::Header`] reports the geometry, and with it how large
//! the [`Work`] buffers and the row buffer must be; from then on every
//! call lends them. [`Event::Row`] means the row buffer holds output row `y`,
//! [`Event::Column`] output column `x` (see Orientation).
//! At end of input the caller calls [`JpegStrip::finish`] until it answers
//! [`Event::End`] or an error. Any input split gives the same rows.
//!
//! A progressive stream also asks for [`Event::Seek`]: the next bytes fed
//! must come from that offset of the stream. A baseline stream seeks only
//! when the strip it is lent is shorter than an MCU row (see Strip below).
//!
//! # Pipeline
//!
//! 1. Markers, tables and the frame header, parsed out of a [`WINDOW`]-byte
//!    input window.
//! 2. One MCU at a time, Huffman-decoded [T.81 F.2.2]. An MCU that runs past
//!    the bytes the window holds is rolled back and decoded again once more
//!    input has arrived, so decoding is resumable without a coroutine.
//! 3. A **scaled inverse DCT** of the block's low coefficients: the 8-point
//!    IDCT of [T.81 A.3.3] evaluated on a coarser grid. The picture is
//!    reconstructed at `N/8`, `N` = 8, 4, 2 or 1, the smallest that still
//!    covers the output extent. A subsampled component's grid is finer by
//!    its subsampling, up to 8, so at `N < 8` chroma comes out at the
//!    picture's resolution with no upsampling. Every coefficient is still
//!    entropy-decoded, but only the grid's are dequantised and transformed.
//!    Blocks outside the crop skip the transform; MCU rows below it are not
//!    decoded at all.
//! 4. Chroma still coarser than the picture (`N` = 8) replicated, then
//!    Y′CbCr → R′G′B′ [T.871 §7].
//! 5. The shared output stage (`strip_out`): an area-weighted box downscale
//!    with exact integer weights, crop folded in, horizontally as each MCU
//!    lands and vertically into one accumulator row; RGB888, or RGB565 with
//!    Floyd–Steinberg error diffusion (`rgb565_ed`, Truffle RFC 0010
//!    Appendix B.2); orientation.
//!
//! # Strip
//!
//! The strip holds the rows of one MCU row, reduced horizontally, until the
//! vertical pass has taken them: `v_max · N` rows ([`Info::strip_rows`]), 16
//! for 4:2:0 at full scale. A strip shorter than that, down to
//! [`Info::strip_min`], is taken in bands: the MCU row is decoded once per
//! band of rows the strip holds, each band but the last ending in an
//! [`Event::Seek`] back to where the row's entropy data starts, with the
//! reader's bits, the DC predictions and the restart count as they were
//! there. The rows are the same; the decode of that MCU row costs once per
//! band. Only rows inside the crop are banded, and a reduced decode
//! (`N < 8`) has rows to spare, so the cost falls on pictures smaller than
//! twice the extent.
//!
//! # Progressive frames, at 1/8
//!
//! A progressive frame [T.81 G.1] is decoded from its DC coefficients alone,
//! at 1/8, with no coefficient store (Truffle RFC 0010 §5.5):
//!
//! 1. **Marker pass.** The stream is read once, front to back. Each DC scan's
//!    entropy-coded segment is located (where it starts and ends), with the
//!    DC tables and restart interval in force for it; AC scans are passed
//!    over by finding the marker that ends them.
//! 2. **Lockstep pass.** The DC scans, up to [`MAX_DC_SCANS`], are then read
//!    together, a cursor each, one MCU row at a time: the first scans
//!    [T.81 G.1.2.1] and the successive-approximation refinements
//!    [T.81 G.1.2.1, G.1.2.2] of every component combine into one row of DC
//!    coefficients, which is one row of the picture at 1/8. Interleaved and
//!    per-component DC scans, with any point transform, are both taken; no
//!    scan is assumed to be the whole DC image. The cursors share the input
//!    window, `WINDOW / MAX_DC_SCANS` bytes each, and refill through
//!    [`Event::Seek`].
//!
//! Chroma comes out at the scaled luma's size or half it, replicated. A
//! stream cut short still decodes from the scans it holds (the refinements
//! it lacks read as zero bits) and then reports [`Status::Truncated`].
//!
//! # Orientation
//!
//! With [`Params::apply_orientation`] (Truffle RFC 0010 B.2, recipe
//! `orientation` 0) the output is the picture as the EXIF orientation says
//! to show it [EXIF 2.32 §4.6.4 A, tag 0x0112], and the target extent is the
//! shown picture's. The pipeline still runs in stored order, a line of the
//! stored picture at a time; orientation decides only the layout and where
//! each finished line goes:
//!
//! | EXIF | Shown as | Each stored line is | Line order |
//! |---|---|---|---|
//! | 1 | as stored | a row, left to right | top first |
//! | 2 | mirrored | a row, right to left | top first |
//! | 3 | turned 180° | a row, right to left | bottom first |
//! | 4 | flipped | a row, left to right | bottom first |
//! | 5 | transposed | a column, top down | left first |
//! | 6 | turned 90° clockwise | a column, top down | right first |
//! | 7 | transversed | a column, bottom up | right first |
//! | 8 | turned 90° anticlockwise | a column, bottom up | left first |
//!
//! For 5–8 the layout (crop or fit) is solved against the extent turned a
//! quarter, and every line arrives as [`Event::Column`]: the row buffer
//! holds that whole column of the shown picture, top to bottom. Where a
//! column lands (a framebuffer, a staging extent transposed afterwards) is
//! the caller's: a strip decoder holds no frame to turn. Error diffusion
//! runs along stored lines, before the turn.
//!
//! # Scope
//!
//! Baseline and extended sequential Huffman DCT, 8-bit samples [T.81 B.2],
//! one component or three interleaved in one scan, sampling factors 1 or 2,
//! restart intervals; progressive Huffman DCT at 1/8 as above. Lossless and
//! hierarchical frames, arithmetic coding, 12-bit samples, non-interleaved
//! sequential colour scans and CMYK are [`Status::Unsupported`].
//!
//! Integer arithmetic within 32 bits; the only divisions are `u32`.

/// The input window: bytes of the stream held at once. One MCU's entropy
/// data must fit, as must every table segment.
pub const WINDOW: usize = 4096;

/// The most DC scans a progressive frame may have: one cursor each.
pub const MAX_DC_SCANS: usize = 4;

/// Bytes of the window each progressive cursor holds.
const CW: usize = WINDOW / MAX_DC_SCANS;

const NONE: u8 = 0xFF;

/// Zig-zag order: the natural index of zig-zag index `k` [T.81 Figure A.6].
const ZZ: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, //
    12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28, //
    35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, //
    58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

// The inverse DCT basis on an N-point grid, 12 fraction bits:
// `T_N[x][u] = round(C(u) · cos((2x + 1)uπ / 2N) · 4096)`, C(0) = 1/√2,
// C(u) = 1 otherwise [T.81 A.3.3]. With the 1/4 of [T.81 A.3.3] the DC
// term gives the block mean on every grid, so each N reconstructs the same
// picture at 1/(8/N) of its size.
const IDCT1: [i32; 1] = [2896];
const IDCT2: [i32; 4] = [2896, 2896, 2896, -2896];
const IDCT4: [i32; 16] = [
    2896, 3784, 2896, 1567, //
    2896, 1567, -2896, -3784, //
    2896, -1567, -2896, 3784, //
    2896, -3784, 2896, -1567,
];
const IDCT8: [i32; 64] = [
    2896, 4017, 3784, 3406, 2896, 2276, 1567, 799, //
    2896, 3406, 1567, -799, -2896, -4017, -3784, -2276, //
    2896, 2276, -1567, -4017, -2896, 799, 3784, 3406, //
    2896, 799, -3784, -2276, 2896, 3406, -1567, -4017, //
    2896, -799, -3784, 2276, 2896, -3406, -1567, 4017, //
    2896, -2276, -1567, 4017, -2896, -799, 3784, -3406, //
    2896, -3406, 1567, 799, -2896, 4017, -3784, 2276, //
    2896, -4017, 3784, -3406, 2896, -2276, 1567, -799,
];

/// Bits of Huffman lookahead: codes this long or shorter decode in one probe.
const LOOK_BITS: u32 = 8;

pub use crate::strip_out::{Fit, OutFormat};
use crate::strip_out::{Geom, Line, Orient, StripOut};

/// Parameters.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Params {
    /// The output extent, 1..=4096 each.
    pub target_w: u16,
    pub target_h: u16,
    pub fit: Fit,
    pub format: OutFormat,
    /// MCUs decoded per call before [`Event::Pause`]; 0 for no bound. A
    /// progressive frame, whose unit is an MCU row of DC, pauses after each
    /// MCU row when it is not 0.
    pub mcus_per_call: u16,
    /// The largest source `W·H` accepted.
    pub max_pixels: u32,
    /// Show the picture as its EXIF orientation says (true), or as stored.
    pub apply_orientation: bool,
}

impl Params {
    pub const fn new(target_w: u16, target_h: u16, fit: Fit, format: OutFormat) -> Self {
        Self {
            target_w,
            target_h,
            fit,
            format,
            mcus_per_call: 0,
            max_pixels: 268_435_456,
            apply_orientation: true,
        }
    }
}

/// Why decoding stopped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    /// The stream does not start with SOI.
    NotJpeg,
    /// The input ended before the picture did.
    Truncated,
    /// The stream breaks the syntax of T.81.
    Corrupt,
    /// A valid stream outside this decoder's scope (see the module docs).
    Unsupported,
    /// Larger than `max_pixels`, or a table segment larger than the window.
    TooLarge,
    /// One MCU's entropy data is larger than the window.
    McuTooLarge,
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
    pub components: u8,
    pub h_max: u8,
    pub v_max: u8,
    /// The EXIF orientation, 1..=8; 1 when absent [EXIF 2.32 §4.6.4 A].
    pub orientation: u8,
    /// `N` of the scaled IDCT: the source is reconstructed at `N/8`.
    pub scale: u8,
    /// The crop, in pixels of the scaled source as stored.
    pub crop_x: u16,
    pub crop_y: u16,
    pub crop_w: u16,
    pub crop_h: u16,
    /// The output size, as shown.
    pub dst_w: u16,
    pub dst_h: u16,
    /// Rows of one MCU row at the scaled size: `v_max · N`. A strip of
    /// this many rows ([`Info::strip_len`]) decodes every MCU row once.
    pub strip_rows: u16,
    pub format: OutFormat,
    /// A progressive frame, decoded at 1/8 from its DC scans.
    pub progressive: bool,
    /// Entries of [`Work::dc`]: one MCU row's DC coefficients; 0 unless
    /// progressive.
    pub dc_row: u32,
    /// The output arrives as columns ([`Event::Column`]): orientation 5–8
    /// applied.
    pub transposed: bool,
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
    /// Length of [`Work::strip`] that decodes every MCU row once: a whole
    /// MCU row of lines.
    pub const fn strip_len(&self) -> usize {
        self.strip_rows as usize * self.line_len() * 3
    }
    /// The shortest [`Work::strip`] taken: one line, or a whole MCU row for
    /// a progressive frame (at most two lines). Between the two, the MCU
    /// row is decoded in bands (see the module docs).
    pub const fn strip_min(&self) -> usize {
        if self.progressive {
            self.strip_len()
        } else {
            self.line_len() * 3
        }
    }
    /// Length of [`Work::vacc`].
    pub const fn vacc_len(&self) -> usize {
        self.line_len() * 3
    }
    /// Length of [`Work::dc`].
    pub const fn dc_len(&self) -> usize {
        self.dc_row as usize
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
/// [`Event::Header`], at least as long as [`Info`] asks. Their contents are
/// the decoder's between calls.
pub struct Work<'a> {
    pub strip: &'a mut [u8],
    pub vacc: &'a mut [u32],
    pub err: &'a mut [i16],
    pub dc: &'a mut [i16],
}

/// What a call produced.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// Every byte offered was taken and more are needed.
    NeedInput,
    /// The frame header and first scan header are parsed.
    Header(Info),
    /// The next bytes fed must start at this offset of the stream (counted
    /// from its first byte, the SOI). Bytes offered before are dropped.
    Seek { offset: u32 },
    /// The row buffer holds output row `y`. Rows come top first, or bottom
    /// first under orientation 3 or 4.
    Row { y: u16 },
    /// The row buffer holds output column `x`, top to bottom (orientation
    /// 5–8 applied). Columns come left first (5, 8) or right first (6, 7).
    Column { x: u16 },
    /// `mcus_per_call` MCUs were decoded; call again.
    Pause,
    /// The last output row has been released.
    End,
    /// Terminal.
    Error(Status),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Huff {
    /// `len << 8 | symbol` for a code of at most [`LOOK_BITS`] bits found by
    /// its next eight bits; 0 for a longer code.
    look: [u16; 256],
    /// MAXCODE by length, −1 for none [T.81 F.2.2.3]; index 17 a sentinel.
    maxcode: [i32; 18],
    /// The HUFFVAL index of a length's first code, less that code.
    valptr: [i32; 17],
    val: [u8; 256],
    ok: bool,
}

impl Huff {
    const EMPTY: Self = Self {
        look: [0; 256],
        maxcode: [-1; 18],
        valptr: [0; 17],
        val: [0; 256],
        ok: false,
    };

    /// Generate the code table from BITS and HUFFVAL [T.81 C.2, F.2.2.3].
    fn build(&mut self, bits: &[u8], vals: &[u8]) -> bool {
        self.look = [0; 256];
        let mut code: u32 = 0;
        let mut k: usize = 0;
        for l in 1..=16usize {
            let n = bits[l - 1] as usize;
            if n == 0 {
                self.maxcode[l] = -1;
            } else {
                self.valptr[l] = k as i32 - code as i32;
                for _ in 0..n {
                    if l as u32 <= LOOK_BITS {
                        let shift = LOOK_BITS - l as u32;
                        let base = (code << shift) as usize;
                        for j in 0..(1usize << shift) {
                            self.look[base + j] = ((l as u16) << 8) | vals[k] as u16;
                        }
                    }
                    code += 1;
                    k += 1;
                }
                self.maxcode[l] = code as i32 - 1;
            }
            if code > (1u32 << l) {
                return false;
            }
            code <<= 1;
        }
        self.maxcode[17] = i32::MAX;
        self.val[..k].copy_from_slice(&vals[..k]);
        self.ok = true;
        true
    }
}

#[derive(Clone, Copy)]
struct Comp {
    id: u8,
    h: u8,
    v: u8,
    tq: u8,
    td: u8,
    ta: u8,
    /// The IDCT grid of this component's blocks, horizontal and vertical.
    nh: u8,
    nv: u8,
}

impl Comp {
    const ZERO: Self = Self {
        id: 0,
        h: 1,
        v: 1,
        tq: 0,
        td: 0,
        ta: 0,
        nh: 8,
        nv: 8,
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Markers,
    Scan,
    /// Progressive marker pass: passing over a scan's entropy-coded data.
    Skip,
    /// Progressive lockstep pass.
    Prog,
    Done,
    Failed(Status),
}

/// The reader's position, saved before an MCU and restored when it starves.
#[derive(Clone, Copy)]
struct Mark {
    rp: usize,
    bitbuf: u32,
    nbits: u32,
    hit_marker: bool,
    pred: [i32; 3],
}

/// Where an MCU row's entropy data starts, for its next band.
#[derive(Clone, Copy)]
struct RowMark {
    /// The stream offset of the reader's next byte.
    offset: u32,
    bitbuf: u32,
    nbits: u32,
    hit_marker: bool,
    pred: [i32; 3],
    mcus_since_restart: u16,
}

impl RowMark {
    const ZERO: Self = Self {
        offset: 0,
        bitbuf: 0,
        nbits: 0,
        hit_marker: false,
        pred: [0; 3],
        mcus_since_restart: 0,
    };
}

/// A progressive DC scan, as the marker pass found it.
#[derive(Clone, Copy)]
struct DcScan {
    ns: u8,
    /// Frame component indices, in scan order.
    comp: [u8; 3],
    /// The DC table bank slot of each, for a first scan.
    tbl: [u8; 3],
    ah: u8,
    al: u8,
    restart_interval: u16,
    /// The entropy-coded segment: `start..end` of the stream.
    start: u32,
    end: u32,
}

impl DcScan {
    const ZERO: Self = Self {
        ns: 0,
        comp: [0; 3],
        tbl: [0; 3],
        ah: 0,
        al: 0,
        restart_interval: 0,
        start: 0,
        end: 0,
    };
}

/// A progressive cursor: its window (`CW` bytes of `win`, holding the
/// stream from `wbase`), its entropy reader, and where it is in the row.
#[derive(Clone, Copy)]
struct Cursor {
    wbase: u32,
    rp: u16,
    we: u16,
    bitbuf: u32,
    nbits: u32,
    hit_marker: bool,
    pred: [i32; 3],
    /// Units of the current MCU row decoded.
    unit: u32,
    since_restart: u16,
}

impl Cursor {
    const ZERO: Self = Self {
        wbase: 0,
        rp: 0,
        we: 0,
        bitbuf: 0,
        nbits: 0,
        hit_marker: false,
        pred: [0; 3],
        unit: 0,
        since_restart: 0,
    };
}

/// What the marker parser did.
enum M {
    Ev(Event),
    More,
    Go,
}

pub struct JpegStrip {
    p: Params,
    phase: Phase,

    win: [u8; WINDOW],
    /// Bytes `keep..we` are held; `rp` is the reader.
    keep: usize,
    rp: usize,
    we: usize,
    eof: bool,
    skip: u32,
    seen_soi: bool,

    // Entropy reader [T.81 F.2.2.5]: MSB-aligned bits.
    bitbuf: u32,
    nbits: u32,
    hit_marker: bool,
    starved: bool,
    /// The entropy data ran out at the end of input and was padded.
    ran_dry: bool,
    /// The reader's window ends where its segment does: running out there
    /// is the segment's end, not starvation.
    at_end: bool,
    /// The stream offset of `win[0]` (marker pass).
    base: u32,

    qt: [[u16; 64]; 4],
    qt_ok: [bool; 4],
    dc: [Huff; 4],
    ac: [Huff; 4],

    frame: bool,
    src_w: u16,
    src_h: u16,
    nf: u8,
    comps: [Comp; 3],
    h_max: u8,
    v_max: u8,
    restart_interval: u16,
    orientation: u8,
    /// Adobe APP14 transform 0 on three components: the samples are R′G′B′.
    rgb: bool,

    progressive: bool,
    /// The orientation applied.
    orient: Orient,
    header_sent: bool,
    scans: [DcScan; MAX_DC_SCANS],
    nscans: u8,
    /// The DC scan being passed over in the marker pass, or `NONE`.
    cur_scan: u8,
    /// DC tables of the first scans live in `ac[..nbank]`: a progressive
    /// frame's AC tables are never needed.
    nbank: u8,
    /// Each component's DC quantiser, from its first DC scan.
    dcq: [u16; 3],
    /// Each component's first entry in [`Work::dc`].
    dc_off: [u32; 3],
    cursors: [Cursor; MAX_DC_SCANS],
    /// The scan whose cursor is in the row, and the one awaiting input.
    pc: u8,
    want: u8,
    row_started: bool,
    started: bool,

    info: Info,
    /// MCUs across and down.
    mcus_x: u16,
    mcus_y: u16,
    mcu_x: u16,
    mcu_y: u16,
    /// MCU rows that hold crop rows: decoding stops after the last one.
    mcu_y_end: u16,
    mcus_since_restart: u16,
    pred: [i32; 3],

    /// The band of the MCU row's rows in the strip: `band_lo..band_hi`, of
    /// its crop rows ending at `band_end`; rows relative to the MCU row.
    band_lo: u16,
    band_hi: u16,
    band_end: u16,
    /// Rows the strip lent holds.
    band_rows: u16,
    /// The MCU row's bands are chosen.
    row_open: bool,
    /// A band is done and another follows: seek back to `row_mark`.
    rewind: bool,
    row_mark: RowMark,

    blk: [i32; 64],
    /// The MCU's samples at the scaled size, a plane per component, each
    /// row `h · N` samples (at most 16 × 16).
    tile: [[u8; 256]; 3],

    out: StripOut,
}

impl JpegStrip {
    pub const fn new(p: Params) -> Self {
        Self {
            p,
            phase: Phase::Markers,
            win: [0; WINDOW],
            keep: 0,
            rp: 0,
            we: 0,
            eof: false,
            skip: 0,
            seen_soi: false,
            bitbuf: 0,
            nbits: 0,
            hit_marker: false,
            starved: false,
            ran_dry: false,
            at_end: false,
            base: 0,
            qt: [[0; 64]; 4],
            qt_ok: [false; 4],
            dc: [Huff::EMPTY; 4],
            ac: [Huff::EMPTY; 4],
            frame: false,
            src_w: 0,
            src_h: 0,
            nf: 0,
            comps: [Comp::ZERO; 3],
            h_max: 1,
            v_max: 1,
            restart_interval: 0,
            orientation: 1,
            rgb: false,
            progressive: false,
            orient: Orient::of(1),
            header_sent: false,
            scans: [DcScan::ZERO; MAX_DC_SCANS],
            nscans: 0,
            cur_scan: NONE,
            nbank: 0,
            dcq: [0; 3],
            dc_off: [0; 3],
            cursors: [Cursor::ZERO; MAX_DC_SCANS],
            pc: 0,
            want: NONE,
            row_started: false,
            started: false,
            info: Info {
                src_w: 0,
                src_h: 0,
                components: 0,
                h_max: 1,
                v_max: 1,
                orientation: 1,
                scale: 8,
                crop_x: 0,
                crop_y: 0,
                crop_w: 0,
                crop_h: 0,
                dst_w: 0,
                dst_h: 0,
                strip_rows: 0,
                format: p.format,
                progressive: false,
                dc_row: 0,
                transposed: false,
            },
            mcus_x: 0,
            mcus_y: 0,
            mcu_x: 0,
            mcu_y: 0,
            mcu_y_end: 0,
            mcus_since_restart: 0,
            pred: [0; 3],
            band_lo: 0,
            band_hi: 0,
            band_end: 0,
            band_rows: 0,
            row_open: false,
            rewind: false,
            row_mark: RowMark::ZERO,
            blk: [0; 64],
            tile: [[0; 256]; 3],
            out: StripOut::new(),
        }
    }

    /// A decoder to [`configure`](Self::configure) in place: assigning a
    /// `const` copies it where it goes, where `new()` would be staged on the
    /// stack first (the state is ~13 KiB, the size of a small stack).
    pub const BLANK: Self = Self::new(Params::new(1, 1, Fit::Fill, OutFormat::Rgb888));

    /// Set the parameters of a decoder that has not been fed: with
    /// [`BLANK`](Self::BLANK), `new(p)` built in place.
    pub fn configure(&mut self, p: Params) {
        self.p = p;
        self.info.format = p.format;
    }

    /// The geometry, once [`Event::Header`] has been reported.
    pub fn info(&self) -> Option<Info> {
        if matches!(self.phase, Phase::Markers) {
            None
        } else {
            Some(self.info)
        }
    }

    /// Take bytes of `input` and run to the next event. `work` and `row` are
    /// not read before [`Event::Header`]; pass empty buffers until then.
    pub fn feed(&mut self, input: &[u8], work: &mut Work, row: &mut [u8]) -> (usize, Event) {
        if let Phase::Failed(s) = self.phase {
            return (0, Event::Error(s));
        }
        if matches!(self.phase, Phase::Prog) {
            // Bytes go to the cursor that asked for them, after those it holds.
            let mut n = 0;
            if self.want != NONE {
                let s = self.want as usize;
                self.want = NONE;
                let end = self.scans[s].end;
                let c = &mut self.cursors[s];
                let at = c.wbase + c.we as u32;
                let room = core::cmp::min(CW - c.we as usize, end.saturating_sub(at) as usize);
                n = core::cmp::min(input.len(), room);
                let o = s * CW + c.we as usize;
                self.win[o..o + n].copy_from_slice(&input[..n]);
                c.we += n as u16;
            }
            let ev = self.run(work, row);
            return (n, ev);
        }
        // Compact: drop what no rollback can return to.
        if self.keep > 0 {
            crate::strip_out::move_down(&mut self.win, self.keep, self.we, 0);
            self.rp -= self.keep;
            self.we -= self.keep;
            self.base += self.keep as u32;
            self.keep = 0;
        }
        let n = core::cmp::min(input.len(), WINDOW - self.we);
        self.win[self.we..self.we + n].copy_from_slice(&input[..n]);
        self.we += n;
        let ev = self.run(work, row);
        (n, ev)
    }

    /// The input has ended: run to the next event without more. After an
    /// [`Event::Seek`] it means the stream ended at the offset asked for;
    /// with no seek outstanding in the lockstep pass it only runs on.
    pub fn finish(&mut self, work: &mut Work, row: &mut [u8]) -> Event {
        if !matches!(self.phase, Phase::Prog) || self.want != NONE {
            self.eof = true;
        }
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
        loop {
            match self.phase {
                Phase::Markers => match self.markers() {
                    Ok(M::Ev(ev)) => return ev,
                    Ok(M::More) => return Event::NeedInput,
                    Ok(M::Go) => {}
                    // A progressive stream cut short decodes from what it has.
                    Err(Status::Truncated) if self.progressive && self.nscans > 0 => {
                        self.ran_dry = true;
                        if let Err(s) = self.end_marker_pass() {
                            return self.fail(s);
                        }
                    }
                    Err(s) => return self.fail(s),
                },
                Phase::Skip => {
                    if !self.skip_scan() {
                        if !self.eof {
                            return Event::NeedInput;
                        }
                        if self.cur_scan != NONE {
                            self.scans[self.cur_scan as usize].end = self.base + self.we as u32;
                        }
                        self.ran_dry = true;
                        if let Err(s) = self.end_marker_pass() {
                            return self.fail(s);
                        }
                    }
                }
                Phase::Prog => return self.prog(work, row),
                Phase::Scan => return self.scan(work, row),
                Phase::Done => return Event::End,
                Phase::Failed(s) => return Event::Error(s),
            }
        }
    }

    // ── Markers [T.81 B.1, B.2] ─────────────────────────────────────────

    /// Parse markers until a scan begins.
    fn markers(&mut self) -> Result<M, Status> {
        loop {
            if self.skip > 0 {
                let n = core::cmp::min(self.skip as usize, self.we - self.rp);
                self.rp += n;
                self.keep = self.rp;
                self.skip -= n as u32;
                if self.skip > 0 {
                    return self.more();
                }
            }
            let avail = self.we - self.rp;
            if avail < 2 {
                return self.more();
            }
            if !self.seen_soi {
                if self.win[self.rp] != 0xFF || self.win[self.rp + 1] != 0xD8 {
                    return Err(Status::NotJpeg);
                }
                self.seen_soi = true;
                self.rp += 2;
                self.keep = self.rp;
                continue;
            }
            if self.win[self.rp] != 0xFF {
                return Err(Status::Corrupt);
            }
            // Fill bytes before a marker [T.81 B.1.1.2].
            if self.win[self.rp + 1] == 0xFF {
                self.rp += 1;
                self.keep = self.rp;
                continue;
            }
            let m = self.win[self.rp + 1];
            match m {
                0x01 | 0xD0..=0xD8 => {
                    self.rp += 2;
                    self.keep = self.rp;
                    continue;
                }
                0xD9 => {
                    if self.progressive && self.nscans == 0 {
                        // Scans, but none with DC: no picture.
                        return Err(Status::Corrupt);
                    }
                    if self.progressive {
                        self.rp += 2;
                        self.keep = self.rp;
                        self.end_marker_pass()?;
                        return Ok(M::Go);
                    }
                    return Err(Status::Truncated);
                }
                _ => {}
            }
            if avail < 4 {
                return self.more();
            }
            let len = u16::from_be_bytes([self.win[self.rp + 2], self.win[self.rp + 3]]) as usize;
            if len < 2 {
                return Err(Status::Corrupt);
            }
            let parsed = matches!(m, 0xC0..=0xCF | 0xDA | 0xDB | 0xDD | 0xE1 | 0xEE);
            if !parsed || (m == 0xE1 && 2 + len > WINDOW) {
                self.rp += 4;
                self.keep = self.rp;
                self.skip = len as u32 - 2;
                continue;
            }
            if 2 + len > WINDOW {
                return Err(Status::TooLarge);
            }
            if avail < 2 + len {
                return self.more();
            }
            let a = self.rp + 4;
            let b = self.rp + 2 + len;
            match m {
                0xC0 | 0xC1 => self.sof(a, b, false)?,
                0xC2 => self.sof(a, b, true)?,
                0xC4 => self.dht(a, b)?,
                0xC3 | 0xC5..=0xC7 | 0xC8..=0xCB | 0xCD..=0xCF | 0xCC => {
                    return Err(Status::Unsupported)
                }
                0xDB => self.dqt(a, b)?,
                0xDD => {
                    if b - a < 2 {
                        return Err(Status::Corrupt);
                    }
                    self.restart_interval = u16::from_be_bytes([self.win[a], self.win[a + 1]]);
                }
                0xE1 => self.app1(a, b),
                0xEE => {
                    // Adobe APP14: "Adobe", version, flags0, flags1, transform.
                    if b - a >= 12 && &self.win[a..a + 5] == b"Adobe" {
                        self.rgb = self.win[a + 11] == 0;
                    }
                }
                0xDA if self.progressive => {
                    self.sos_progressive(a, b)?;
                    self.rp = b;
                    self.keep = b;
                    if self.cur_scan != NONE {
                        self.scans[self.cur_scan as usize].start = self.base + b as u32;
                    }
                    self.phase = Phase::Skip;
                    if !self.header_sent {
                        self.header_sent = true;
                        self.begin_scan()?;
                        self.phase = Phase::Skip;
                        return Ok(M::Ev(Event::Header(self.info)));
                    }
                    return Ok(M::Go);
                }
                0xDA => {
                    self.sos(a, b)?;
                    self.rp = b;
                    self.keep = b;
                    self.begin_scan()?;
                    return Ok(M::Ev(Event::Header(self.info)));
                }
                _ => {}
            }
            self.rp = b;
            self.keep = b;
        }
    }

    fn more(&self) -> Result<M, Status> {
        if self.eof {
            Err(Status::Truncated)
        } else {
            Ok(M::More)
        }
    }

    /// SOF0, SOF1 or SOF2 [T.81 B.2.2].
    fn sof(&mut self, a: usize, b: usize, progressive: bool) -> Result<(), Status> {
        if self.frame {
            return Err(Status::Corrupt);
        }
        let s = &self.win[a..b];
        if s.len() < 6 {
            return Err(Status::Corrupt);
        }
        if s[0] != 8 {
            return Err(Status::Unsupported);
        }
        let h = u16::from_be_bytes([s[1], s[2]]);
        let w = u16::from_be_bytes([s[3], s[4]]);
        let nf = s[5];
        if h == 0 {
            // Height from a DNL marker [T.81 B.2.5].
            return Err(Status::Unsupported);
        }
        if w == 0 {
            return Err(Status::Corrupt);
        }
        if nf != 1 && nf != 3 {
            return Err(Status::Unsupported);
        }
        if s.len() < 6 + 3 * nf as usize {
            return Err(Status::Corrupt);
        }
        match (w as u32).checked_mul(h as u32) {
            Some(px) if px <= self.p.max_pixels => {}
            _ => return Err(Status::TooLarge),
        }
        let mut hm = 1u8;
        let mut vm = 1u8;
        for i in 0..nf as usize {
            let c = &s[6 + 3 * i..9 + 3 * i];
            let (hs, vs) = (c[1] >> 4, c[1] & 15);
            if hs == 0 || vs == 0 || c[2] > 3 {
                return Err(Status::Corrupt);
            }
            if hs > 2 || vs > 2 {
                return Err(Status::Unsupported);
            }
            self.comps[i] = Comp {
                id: c[0],
                h: hs,
                v: vs,
                tq: c[2],
                td: 0,
                ta: 0,
                nh: 8,
                nv: 8,
            };
            hm = hm.max(hs);
            vm = vm.max(vs);
        }
        if nf == 1 {
            // A one-component scan is non-interleaved: its MCU is one block
            // whatever the sampling factors say [T.81 A.2.2].
            self.comps[0].h = 1;
            self.comps[0].v = 1;
            hm = 1;
            vm = 1;
        }
        self.frame = true;
        self.progressive = progressive;
        self.nbank = 0;
        self.src_w = w;
        self.src_h = h;
        self.nf = nf;
        self.h_max = hm;
        self.v_max = vm;
        Ok(())
    }

    /// DHT [T.81 B.2.4.2].
    fn dht(&mut self, a: usize, b: usize) -> Result<(), Status> {
        let mut i = a;
        while i < b {
            if b - i < 17 {
                return Err(Status::Corrupt);
            }
            let tc = self.win[i] >> 4;
            let th = (self.win[i] & 15) as usize;
            if tc > 1 || th > 3 {
                return Err(Status::Corrupt);
            }
            let mut bits = [0u8; 16];
            bits.copy_from_slice(&self.win[i + 1..i + 17]);
            let total: usize = bits.iter().map(|&n| n as usize).sum();
            if total > 256 || b - i < 17 + total {
                return Err(Status::Corrupt);
            }
            if tc == 1 && self.progressive {
                // The bank holds DC tables; AC scans are passed over.
                i += 17 + total;
                continue;
            }
            let mut vals = [0u8; 256];
            vals[..total].copy_from_slice(&self.win[i + 17..i + 17 + total]);
            let t = if tc == 0 {
                &mut self.dc[th]
            } else {
                &mut self.ac[th]
            };
            if !t.build(&bits, &vals[..total]) {
                return Err(Status::Corrupt);
            }
            i += 17 + total;
        }
        Ok(())
    }

    /// DQT [T.81 B.2.4.1], stored in natural order.
    fn dqt(&mut self, a: usize, b: usize) -> Result<(), Status> {
        let mut i = a;
        while i < b {
            let pq = self.win[i] >> 4;
            let tq = (self.win[i] & 15) as usize;
            if pq > 1 || tq > 3 {
                return Err(Status::Corrupt);
            }
            let n = if pq == 0 { 64 } else { 128 };
            if b - i < 1 + n {
                return Err(Status::Corrupt);
            }
            for (k, &z) in ZZ.iter().enumerate() {
                let q = if pq == 0 {
                    self.win[i + 1 + k] as u16
                } else {
                    u16::from_be_bytes([self.win[i + 1 + 2 * k], self.win[i + 2 + 2 * k]])
                };
                self.qt[tq][z as usize] = q;
            }
            self.qt_ok[tq] = true;
            i += 1 + n;
        }
        Ok(())
    }

    /// APP1 EXIF: the IFD0 Orientation tag (0x0112) [EXIF 2.32 §4.6.2,
    /// §4.6.4 A]. Anything malformed leaves the orientation at 1.
    fn app1(&mut self, a: usize, b: usize) {
        let s = &self.win[a..b];
        if s.len() < 14 || &s[..6] != b"Exif\0\0" {
            return;
        }
        if let Some(o) = crate::strip_out::exif_orientation(&s[6..]) {
            self.orientation = o;
        }
    }

    /// SOS [T.81 B.2.3].
    fn sos(&mut self, a: usize, b: usize) -> Result<(), Status> {
        if !self.frame {
            return Err(Status::Corrupt);
        }
        let s = &self.win[a..b];
        if s.is_empty() {
            return Err(Status::Corrupt);
        }
        let ns = s[0] as usize;
        if s.len() < 1 + 2 * ns + 3 {
            return Err(Status::Corrupt);
        }
        if ns != self.nf as usize {
            // A colour frame in several scans needs the whole coefficient
            // plane: out of scope.
            return Err(Status::Unsupported);
        }
        for i in 0..ns {
            let cs = s[1 + 2 * i];
            let t = s[2 + 2 * i];
            let Some(c) = self.comps[..self.nf as usize]
                .iter_mut()
                .find(|c| c.id == cs)
            else {
                return Err(Status::Corrupt);
            };
            c.td = t >> 4;
            c.ta = t & 15;
            if c.td > 3 || c.ta > 3 {
                return Err(Status::Corrupt);
            }
        }
        let ss = s[1 + 2 * ns];
        let se = s[2 + 2 * ns];
        let ahal = s[3 + 2 * ns];
        if ss != 0 || se != 63 || ahal != 0 {
            return Err(Status::Corrupt);
        }
        for c in &self.comps[..self.nf as usize] {
            if !self.qt_ok[c.tq as usize]
                || !self.dc[c.td as usize].ok
                || !self.ac[c.ta as usize].ok
            {
                return Err(Status::Corrupt);
            }
        }
        Ok(())
    }

    /// SOS of a progressive frame [T.81 B.2.3, G.1.1.1]: a DC scan is
    /// recorded (with snapshots of its DC tables), an AC scan only checked.
    fn sos_progressive(&mut self, a: usize, b: usize) -> Result<(), Status> {
        self.cur_scan = NONE;
        let s = &self.win[a..b];
        if s.is_empty() {
            return Err(Status::Corrupt);
        }
        let ns = s[0] as usize;
        if ns == 0 || ns > self.nf as usize || s.len() < 1 + 2 * ns + 3 {
            return Err(Status::Corrupt);
        }
        let ss = s[1 + 2 * ns];
        let se = s[2 + 2 * ns];
        let ah = s[3 + 2 * ns] >> 4;
        let al = s[3 + 2 * ns] & 15;
        if ss > 63 || se > 63 || se < ss || al > 13 {
            return Err(Status::Corrupt);
        }
        if ss > 0 {
            // AC: one component, a band [T.81 G.1.1.1.1].
            return if ns == 1 {
                Ok(())
            } else {
                Err(Status::Corrupt)
            };
        }
        if se != 0 {
            return Err(Status::Corrupt);
        }
        if self.nscans as usize == MAX_DC_SCANS {
            return Err(Status::Unsupported);
        }
        let mut sc = DcScan {
            ns: ns as u8,
            ah,
            al,
            restart_interval: self.restart_interval,
            ..DcScan::ZERO
        };
        for i in 0..ns {
            let cs = s[1 + 2 * i];
            let td = (s[2 + 2 * i] >> 4) as usize;
            let Some(ci) = self.comps[..self.nf as usize]
                .iter()
                .position(|c| c.id == cs)
            else {
                return Err(Status::Corrupt);
            };
            sc.comp[i] = ci as u8;
            if ah != 0 {
                continue;
            }
            // A first scan: its table, and the component's quantiser.
            let tq = self.comps[ci].tq as usize;
            if td > 3 || !self.dc[td].ok || !self.qt_ok[tq] {
                return Err(Status::Corrupt);
            }
            self.dcq[ci] = self.qt[tq][0];
            let nb = self.nbank as usize;
            sc.tbl[i] = match self.ac[..nb].iter().position(|t| *t == self.dc[td]) {
                Some(k) => k as u8,
                None if nb < 4 => {
                    self.ac[nb] = self.dc[td];
                    self.nbank += 1;
                    nb as u8
                }
                None => return Err(Status::Unsupported),
            };
        }
        self.cur_scan = self.nscans;
        self.scans[self.nscans as usize] = sc;
        self.nscans += 1;
        Ok(())
    }

    /// Pass over entropy-coded data to the marker that ends it [T.81 B.1.1.5].
    /// `false`: more input.
    fn skip_scan(&mut self) -> bool {
        loop {
            let Some(k) = self.win[self.rp..self.we].iter().position(|&b| b == 0xFF) else {
                self.rp = self.we;
                self.keep = self.rp;
                return false;
            };
            self.rp += k;
            if self.rp + 1 >= self.we {
                self.keep = self.rp;
                return false;
            }
            match self.win[self.rp + 1] {
                // A stuffed byte or a restart marker: still the segment.
                0x00 | 0xD0..=0xD7 => self.rp += 2,
                // Fill byte.
                0xFF => self.rp += 1,
                _ => {
                    if self.cur_scan != NONE {
                        self.scans[self.cur_scan as usize].end = self.base + self.rp as u32;
                    }
                    self.cur_scan = NONE;
                    self.keep = self.rp;
                    self.phase = Phase::Markers;
                    return true;
                }
            }
        }
    }

    /// The marker pass is over: set the cursors at their scans.
    fn end_marker_pass(&mut self) -> Result<(), Status> {
        if self.nscans == 0 || !self.header_sent {
            return Err(Status::Corrupt);
        }
        for s in 0..self.nscans as usize {
            self.cursors[s] = Cursor {
                wbase: self.scans[s].start,
                ..Cursor::ZERO
            };
        }
        self.cur_scan = NONE;
        // The end of input the marker pass met is not the cursors': they
        // ask for theirs.
        self.eof = false;
        self.keep = 0;
        self.rp = 0;
        self.we = 0;
        self.pc = 0;
        self.want = NONE;
        self.row_started = false;
        self.phase = Phase::Prog;
        Ok(())
    }

    // ── Geometry ────────────────────────────────────────────────────────

    /// Crop and output size at scale `n` for this frame.
    fn layout(&self, n: u32) -> (u32, u32, u32, u32, u32, u32) {
        let sw = (self.src_w as u32 * n).div_ceil(8);
        let sh = (self.src_h as u32 * n).div_ceil(8);
        // The extent in stored orientation.
        let (tw, th) = if self.orient.transposed {
            (self.p.target_h as u32, self.p.target_w as u32)
        } else {
            (self.p.target_w as u32, self.p.target_h as u32)
        };
        crate::strip_out::layout(sw, sh, tw, th, self.p.fit)
    }

    fn begin_scan(&mut self) -> Result<(), Status> {
        let tw = self.p.target_w;
        let th = self.p.target_h;
        if tw == 0 || th == 0 || tw > 4096 || th > 4096 {
            return Err(Status::BadParams);
        }
        let o = if self.p.apply_orientation {
            self.orientation
        } else {
            1
        };
        self.orient = Orient::of(o);
        // The output size at full scale, then the smallest N that still
        // covers it. A progressive frame has only 1/8 to offer.
        let (n, dw8, dh8) = if self.progressive {
            let (_, _, _, _, dw, dh) = self.layout(1);
            (1, dw, dh)
        } else {
            let (_, _, _, _, dw8, dh8) = self.layout(8);
            let mut n = 8u32;
            for cand in [1u32, 2, 4] {
                let (_, _, cw, ch, _, _) = self.layout(cand);
                if cw >= dw8 && ch >= dh8 {
                    n = cand;
                    break;
                }
            }
            (n, dw8, dh8)
        };
        let (cx, cy, cw, ch, _, _) = self.layout(n);
        let prog = self.progressive;
        for c in self.comps[..self.nf as usize].iter_mut() {
            if prog {
                (c.nh, c.nv) = (1, 1);
            } else {
                c.nh = core::cmp::min(8, n * (self.h_max / c.h.max(1)) as u32) as u8;
                c.nv = core::cmp::min(8, n * (self.v_max / c.v.max(1)) as u32) as u8;
            }
        }
        let mh = self.v_max as u32 * n;
        self.mcus_x = (self.src_w as u32).div_ceil(8 * self.h_max.max(1) as u32) as u16;
        self.mcus_y = (self.src_h as u32).div_ceil(8 * self.v_max.max(1) as u32) as u16;
        let mut dc_row = 0u32;
        for (c, off) in self.comps[..self.nf as usize]
            .iter()
            .zip(self.dc_off.iter_mut())
        {
            *off = dc_row;
            dc_row += (c.h * c.v) as u32 * self.mcus_x as u32;
        }
        self.mcu_y_end = ((cy + ch).div_ceil(mh.max(1))) as u16;
        self.info = Info {
            src_w: self.src_w,
            src_h: self.src_h,
            components: self.nf,
            h_max: self.h_max,
            v_max: self.v_max,
            orientation: self.orientation,
            scale: n as u8,
            crop_x: cx as u16,
            crop_y: cy as u16,
            crop_w: cw as u16,
            crop_h: ch as u16,
            dst_w: if self.orient.transposed { dh8 } else { dw8 } as u16,
            dst_h: if self.orient.transposed { dw8 } else { dh8 } as u16,
            strip_rows: mh as u16,
            format: self.p.format,
            progressive: prog,
            dc_row: if prog { dc_row } else { 0 },
            transposed: self.orient.transposed,
        };
        self.phase = Phase::Scan;
        self.mcu_x = 0;
        self.mcu_y = 0;
        self.mcus_since_restart = 0;
        self.pred = [0; 3];
        self.bitbuf = 0;
        self.nbits = 0;
        self.hit_marker = false;
        // The whole MCU row, one band: what the progressive pass keeps.
        self.band_lo = 0;
        self.band_hi = mh as u16;
        self.band_end = mh as u16;
        self.row_open = false;
        self.rewind = false;
        self.out.begin(Geom {
            crop_x: cx,
            crop_y: cy,
            crop_w: cw,
            crop_h: ch,
            line_len: self.info.line_len() as u32,
            lines: self.info.lines() as u32,
            format: self.p.format,
            orient: self.orient,
        });
        Ok(())
    }

    // ── Scan ────────────────────────────────────────────────────────────

    fn scan(&mut self, work: &mut Work, row: &mut [u8]) -> Event {
        let info = self.info;
        if work.strip.len() < info.strip_min()
            || work.vacc.len() < info.vacc_len()
            || work.err.len() < info.err_len()
            || row.len() < info.row_bytes()
        {
            return self.fail(Status::NoRoom);
        }
        let held = work.strip.len() / (info.line_len() * 3).max(1);
        self.band_rows = core::cmp::min(held, info.strip_rows as usize) as u16;
        if !self.started {
            self.started = true;
            self.out.clear(work.vacc, work.err);
        }
        let mut budget = self.p.mcus_per_call as u32;
        loop {
            if let Some(ev) = self.drain(work, row) {
                return ev;
            }
            // The band's rows have gone: the next band decodes the MCU row
            // again from its start.
            if self.rewind {
                self.rewind = false;
                let m = self.row_mark;
                self.base = m.offset;
                self.keep = 0;
                self.rp = 0;
                self.we = 0;
                self.eof = false;
                self.bitbuf = m.bitbuf;
                self.nbits = m.nbits;
                self.hit_marker = m.hit_marker;
                self.pred = m.pred;
                self.mcus_since_restart = m.mcus_since_restart;
                return Event::Seek { offset: m.offset };
            }
            // A restart marker is due [T.81 E.1.4, F.2.1.3.1].
            if self.restart_interval > 0 && self.mcus_since_restart == self.restart_interval {
                if self.we - self.rp < 2 {
                    if self.eof {
                        return self.fail(Status::Truncated);
                    }
                    return Event::NeedInput;
                }
                // The reader stops at a marker, so the bytes at `rp` are it,
                // after any fill bytes [T.81 B.1.1.2].
                while self.we - self.rp >= 3
                    && self.win[self.rp] == 0xFF
                    && self.win[self.rp + 1] == 0xFF
                {
                    self.rp += 1;
                }
                if self.win[self.rp] != 0xFF || !(0xD0..=0xD7).contains(&self.win[self.rp + 1]) {
                    return self.fail(Status::Corrupt);
                }
                self.rp += 2;
                self.keep = self.rp;
                self.bitbuf = 0;
                self.nbits = 0;
                self.hit_marker = false;
                self.pred = [0; 3];
                self.mcus_since_restart = 0;
            }
            if self.mcu_x == 0 && !self.row_open {
                self.open_row();
            }
            let mark = Mark {
                rp: self.rp,
                bitbuf: self.bitbuf,
                nbits: self.nbits,
                hit_marker: self.hit_marker,
                pred: self.pred,
            };
            self.starved = false;
            let res = self.decode_mcu();
            if self.starved {
                self.rp = mark.rp;
                self.bitbuf = mark.bitbuf;
                self.nbits = mark.nbits;
                self.hit_marker = mark.hit_marker;
                self.pred = mark.pred;
                if mark.rp == 0 && self.we == WINDOW {
                    return self.fail(Status::McuTooLarge);
                }
                return Event::NeedInput;
            }
            if let Err(s) = res {
                return self.fail(s);
            }
            self.keep = self.rp;
            self.mcus_since_restart += 1;
            self.horizontal(work);
            self.mcu_x += 1;
            if self.mcu_x == self.mcus_x {
                self.mcu_x = 0;
                self.end_mcu_row();
                if self.band_hi < self.band_end {
                    self.band_lo = self.band_hi;
                    self.band_hi = core::cmp::min(self.band_hi + self.band_rows, self.band_end);
                    self.rewind = true;
                } else {
                    self.row_open = false;
                    self.mcu_y += 1;
                }
            }
            if budget > 0 {
                budget -= 1;
                if budget == 0 && !self.out.pending() {
                    return Event::Pause;
                }
            }
        }
    }

    /// Choose the bands of the MCU row about to be decoded: its crop rows,
    /// as many at a time as the strip holds; where its data starts, when
    /// there is more than one band.
    fn open_row(&mut self) {
        let i = self.info;
        let mh = i.strip_rows as u32;
        let y0 = self.mcu_y as u32 * mh;
        let top = i.crop_y as u32;
        let bottom = top + i.crop_h as u32;
        let a = top.saturating_sub(y0).min(mh) as u16;
        let b = bottom.saturating_sub(y0).min(mh) as u16;
        if a >= b {
            (self.band_lo, self.band_hi, self.band_end) = (0, 0, 0);
        } else {
            self.band_lo = a;
            self.band_hi = core::cmp::min(a + self.band_rows, b);
            self.band_end = b;
        }
        if self.band_hi < self.band_end {
            self.row_mark = RowMark {
                offset: self.base + self.rp as u32,
                bitbuf: self.bitbuf,
                nbits: self.nbits,
                hit_marker: self.hit_marker,
                pred: self.pred,
                mcus_since_restart: self.mcus_since_restart,
            };
        }
        self.row_open = true;
    }

    /// Strip rows waiting for the vertical pass, then the end of the
    /// picture: `Some` when either has an event.
    fn drain(&mut self, work: &mut Work, row: &mut [u8]) -> Option<Event> {
        if let Some(l) = self.out.next_line(work.strip, work.vacc, work.err, row) {
            if self.out.finished() {
                self.phase = if self.ran_dry {
                    Phase::Failed(Status::Truncated)
                } else {
                    Phase::Done
                };
            }
            return Some(match l {
                Line::Row(y) => Event::Row { y },
                Line::Column(x) => Event::Column { x },
            });
        }
        if self.mcu_y >= self.mcu_y_end || self.mcu_y >= self.mcus_y {
            if self.ran_dry {
                return Some(self.fail(Status::Truncated));
            }
            self.phase = Phase::Done;
            return Some(Event::End);
        }
        None
    }

    // ── Progressive lockstep pass ───────────────────────────────────────

    fn prog(&mut self, work: &mut Work, row: &mut [u8]) -> Event {
        let info = self.info;
        if work.strip.len() < info.strip_len()
            || work.vacc.len() < info.vacc_len()
            || work.err.len() < info.err_len()
            || work.dc.len() < info.dc_len()
            || row.len() < info.row_bytes()
        {
            return self.fail(Status::NoRoom);
        }
        if !self.started {
            self.started = true;
            self.out.clear(work.vacc, work.err);
        }
        loop {
            if let Some(ev) = self.drain(work, row) {
                return ev;
            }
            // Every DC scan's share of this MCU row, in stream order: a
            // component's first scan precedes its refinements.
            if !self.row_started {
                self.row_started = true;
                work.dc[..info.dc_len()].fill(0);
            }
            while (self.pc as usize) < self.nscans as usize {
                let s = self.pc as usize;
                match self.cursor_row(s, work.dc) {
                    Err(e) => return self.fail(e),
                    Ok(Some(offset)) => {
                        self.want = s as u8;
                        self.eof = false;
                        return Event::Seek { offset };
                    }
                    Ok(None) => {
                        self.cursors[s].unit = 0;
                        self.pc += 1;
                    }
                }
            }
            self.pc = 0;
            self.row_started = false;
            for mx in 0..self.mcus_x {
                self.mcu_x = mx;
                if self.mcu_in_crop() {
                    self.dc_tile(work.dc);
                    self.horizontal(work);
                }
            }
            self.mcu_x = 0;
            self.end_mcu_row();
            self.mcu_y += 1;
            if self.p.mcus_per_call > 0 {
                return Event::Pause;
            }
        }
    }

    /// The MCU at `mcu_x` from the row's DC coefficients: each block is one
    /// sample, its mean [T.81 A.3.3].
    fn dc_tile(&mut self, dc: &[i16]) {
        let mx = self.mcu_x as usize;
        let row = self.mcus_x as usize;
        for ci in 0..self.nf as usize {
            let c = self.comps[ci];
            let (h, v) = (c.h as usize, c.v as usize);
            let q = self.dcq[ci] as i32;
            for by in 0..v {
                for bx in 0..h {
                    let k = self.dc_off[ci] as usize + by * row * h + mx * h + bx;
                    let f = clamp_coef((dc[k] as i32).saturating_mul(q));
                    self.tile[ci][by * h + bx] = clamp8(((f + 4) >> 3) + 128);
                }
            }
        }
    }

    /// Units of scan `s` in the current MCU row: MCUs when interleaved,
    /// else the component's block rows of this MCU row times its blocks
    /// across [T.81 A.2.2].
    fn units_in_row(&self, s: usize) -> u32 {
        let sc = &self.scans[s];
        if sc.ns > 1 {
            return self.mcus_x as u32;
        }
        let (bw, bh) = self.comp_blocks(sc.comp[0] as usize);
        let v = self.comps[sc.comp[0] as usize].v as u32;
        let first = self.mcu_y as u32 * v;
        let rows = core::cmp::min(v, bh.saturating_sub(first));
        rows * bw
    }

    /// A component's blocks across and down in a non-interleaved scan:
    /// `⌈⌈X·h/h_max⌉/8⌉` by `⌈⌈Y·v/v_max⌉/8⌉` [T.81 A.1.1].
    fn comp_blocks(&self, ci: usize) -> (u32, u32) {
        let c = &self.comps[ci];
        let xc = (self.src_w as u32 * c.h as u32).div_ceil(self.h_max.max(1) as u32);
        let yc = (self.src_h as u32 * c.v as u32).div_ceil(self.v_max.max(1) as u32);
        (xc.div_ceil(8), yc.div_ceil(8))
    }

    /// Run scan `s`'s cursor through its units of the current MCU row.
    /// `Some(offset)`: it needs the stream from `offset` first.
    fn cursor_row(&mut self, s: usize, dc: &mut [i16]) -> Result<Option<u32>, Status> {
        let units = self.units_in_row(s);
        let sc = self.scans[s];
        // Load the cursor into the reader.
        let c = self.cursors[s];
        let w0 = s * CW;
        self.rp = w0 + c.rp as usize;
        self.we = w0 + c.we as usize;
        self.bitbuf = c.bitbuf;
        self.nbits = c.nbits;
        self.hit_marker = c.hit_marker;
        self.pred = c.pred;
        self.at_end = c.wbase + c.we as u32 >= sc.end;
        let mut unit = c.unit;
        let mut since = c.since_restart;
        let mut res = Ok(None);
        while unit < units {
            let mark = Mark {
                rp: self.rp,
                bitbuf: self.bitbuf,
                nbits: self.nbits,
                hit_marker: self.hit_marker,
                pred: self.pred,
            };
            self.starved = false;
            let restart = sc.restart_interval > 0 && since == sc.restart_interval;
            let r = if restart {
                self.restart()
            } else {
                self.dc_unit(&sc, unit, dc)
            };
            if self.starved {
                self.rp = mark.rp;
                self.bitbuf = mark.bitbuf;
                self.nbits = mark.nbits;
                self.hit_marker = mark.hit_marker;
                self.pred = mark.pred;
                res = self.refill(s);
                break;
            }
            if let Err(e) = r {
                res = Err(e);
                break;
            }
            if restart {
                since = 0;
            } else {
                unit += 1;
                since += 1;
            }
        }
        // Save it back; a refill has already set its window.
        let c = &mut self.cursors[s];
        if !matches!(res, Ok(Some(_))) {
            c.rp = (self.rp - w0) as u16;
            c.we = (self.we - w0) as u16;
        } else {
            c.rp = 0;
        }
        c.bitbuf = self.bitbuf;
        c.nbits = self.nbits;
        c.hit_marker = self.hit_marker;
        c.pred = self.pred;
        c.unit = unit;
        c.since_restart = since;
        self.at_end = false;
        res
    }

    /// Cursor `s` starved at `rp`: keep its unread bytes at the front of its
    /// window and ask for those that follow.
    fn refill(&mut self, s: usize) -> Result<Option<u32>, Status> {
        let w0 = s * CW;
        let used = self.rp - w0;
        let held = self.we - self.rp;
        if used == 0 && held == CW {
            return Err(Status::McuTooLarge);
        }
        crate::strip_out::move_down(&mut self.win, self.rp, self.we, w0);
        let c = &mut self.cursors[s];
        c.wbase += used as u32;
        c.we = held as u16;
        Ok(Some(c.wbase + held as u32))
    }

    /// A restart marker [T.81 E.1.4, F.2.1.3.1], in a cursor.
    fn restart(&mut self) -> Result<(), Status> {
        loop {
            if self.we - self.rp < 2 {
                if self.at_end || self.eof {
                    return Err(Status::Corrupt);
                }
                self.starved = true;
                return Ok(());
            }
            if self.win[self.rp] == 0xFF && self.win[self.rp + 1] == 0xFF {
                self.rp += 1;
                continue;
            }
            break;
        }
        if self.win[self.rp] != 0xFF || !(0xD0..=0xD7).contains(&self.win[self.rp + 1]) {
            return Err(Status::Corrupt);
        }
        self.rp += 2;
        self.bitbuf = 0;
        self.nbits = 0;
        self.hit_marker = false;
        self.pred = [0; 3];
        Ok(())
    }

    /// One unit of a DC scan into the row's coefficients: a first scan
    /// codes `DC >> Al` differentially, a refinement one bit `Al` per block
    /// [T.81 G.1.2.1, G.1.2.2].
    fn dc_unit(&mut self, sc: &DcScan, unit: u32, dc: &mut [i16]) -> Result<(), Status> {
        let row = self.mcus_x as u32;
        let al = sc.al as u32;
        let mut block = |me: &mut Self, i: usize, k: usize| -> Result<(), Status> {
            if sc.ah == 0 {
                let t = me.huff(true, sc.tbl[i] as usize)?;
                if t > 11 {
                    return Err(Status::Corrupt);
                }
                let diff = me.receive_extend(t as u32);
                me.pred[i] = me.pred[i].wrapping_add(diff);
                dc[k] = (me.pred[i] << al).clamp(-32768, 32767) as i16;
            } else {
                me.fill();
                let bit = (me.bitbuf >> 31) as i16;
                me.consume(1);
                dc[k] |= bit << al;
            }
            Ok(())
        };
        if sc.ns > 1 {
            for i in 0..sc.ns as usize {
                let ci = sc.comp[i] as usize;
                let c = self.comps[ci];
                let (h, v) = (c.h as u32, c.v as u32);
                for by in 0..v {
                    for bx in 0..h {
                        let k = self.dc_off[ci] + by * row * h + unit * h + bx;
                        block(self, i, k as usize)?;
                        if self.starved {
                            return Ok(());
                        }
                    }
                }
            }
        } else {
            let ci = sc.comp[0] as usize;
            let (bw, _) = self.comp_blocks(ci);
            let h = self.comps[ci].h as u32;
            let bw = bw.max(1);
            let (r, bx) = (unit / bw, unit % bw);
            let k = self.dc_off[ci] + r * row * h + bx;
            block(self, 0, k as usize)?;
        }
        Ok(())
    }

    /// Whether the MCU at (`mcu_x`, `mcu_y`) touches the crop.
    fn mcu_in_crop(&self) -> bool {
        let n = self.info.scale as u32;
        let mw = self.h_max as u32 * n;
        let mh = self.v_max as u32 * n;
        let x0 = self.mcu_x as u32 * mw;
        let y0 = self.mcu_y as u32 * mh;
        let i = &self.info;
        x0 < (i.crop_x + i.crop_w) as u32
            && x0 + mw > i.crop_x as u32
            && y0 < (i.crop_y + i.crop_h) as u32
            && y0 + mh > i.crop_y as u32
    }

    fn decode_mcu(&mut self) -> Result<(), Status> {
        let need = self.mcu_in_crop();
        for ci in 0..self.nf as usize {
            let c = self.comps[ci];
            let (nh, nv) = (c.nh as usize, c.nv as usize);
            for by in 0..c.v as usize {
                for bx in 0..c.h as usize {
                    self.decode_block(ci, need)?;
                    if self.starved {
                        return Ok(());
                    }
                    if need {
                        self.idct(ci, bx * nh, by * nv, c.h as usize * nh);
                    }
                }
            }
        }
        Ok(())
    }

    // ── Entropy decoding [T.81 F.2.2] ───────────────────────────────────

    /// The next byte of entropy-coded data, unstuffed; 0 past a marker, at
    /// the end of input, or past the window (which marks the MCU starved).
    fn next_byte(&mut self) -> u32 {
        if self.hit_marker {
            return 0;
        }
        if self.rp >= self.we {
            self.dry();
            return 0;
        }
        let b = self.win[self.rp];
        if b != 0xFF {
            self.rp += 1;
            return b as u32;
        }
        if self.rp + 1 >= self.we {
            self.dry();
            return 0;
        }
        if self.win[self.rp + 1] == 0 {
            self.rp += 2;
            return 0xFF;
        }
        // A marker: leave it in place.
        self.hit_marker = true;
        0
    }

    /// The reader has run out of held bytes.
    fn dry(&mut self) {
        if self.at_end {
            // The segment's end: as at a marker.
            self.hit_marker = true;
        } else if self.eof {
            self.hit_marker = true;
            self.ran_dry = true;
        } else {
            self.starved = true;
        }
    }

    fn fill(&mut self) {
        while self.nbits <= 24 {
            let b = self.next_byte();
            self.bitbuf |= b << (24 - self.nbits);
            self.nbits += 8;
        }
    }

    fn consume(&mut self, n: u32) {
        self.bitbuf <<= n;
        self.nbits -= n;
    }

    /// DECODE [T.81 F.2.2.3], with an eight-bit lookahead.
    fn huff(&mut self, ac: bool, t: usize) -> Result<u8, Status> {
        self.fill();
        let tbl = if ac { &self.ac[t] } else { &self.dc[t] };
        let e = tbl.look[(self.bitbuf >> 24) as usize];
        if e != 0 {
            self.consume((e >> 8) as u32);
            return Ok(e as u8);
        }
        for l in (LOOK_BITS as usize + 1)..=16 {
            let code = (self.bitbuf >> (32 - l)) as i32;
            if code <= tbl.maxcode[l] {
                let idx = tbl.valptr[l] + code;
                if !(0..256).contains(&idx) {
                    return Err(Status::Corrupt);
                }
                let v = tbl.val[idx as usize];
                self.consume(l as u32);
                return Ok(v);
            }
        }
        Err(Status::Corrupt)
    }

    /// RECEIVE and EXTEND [T.81 F.2.2.1].
    fn receive_extend(&mut self, s: u32) -> i32 {
        if s == 0 {
            return 0;
        }
        self.fill();
        let v = self.bitbuf >> (32 - s);
        self.consume(s);
        if v < (1 << (s - 1)) {
            v as i32 - (1i32 << s) + 1
        } else {
            v as i32
        }
    }

    /// One block [T.81 F.2.2.1, F.2.2.2]. When `need`, the coefficients of
    /// the component's grid are dequantised into `blk` (natural order).
    fn decode_block(&mut self, ci: usize, need: bool) -> Result<(), Status> {
        let c = self.comps[ci];
        let (nh, nv) = (c.nh as usize, c.nv as usize);
        let q = c.tq as usize;
        if need {
            for r in 0..nv {
                self.blk[r * 8..r * 8 + nh].fill(0);
            }
        }
        let t = self.huff(false, c.td as usize)?;
        if t > 11 {
            return Err(Status::Corrupt);
        }
        let diff = self.receive_extend(t as u32);
        self.pred[ci] = self.pred[ci].wrapping_add(diff);
        if need {
            self.blk[0] = clamp_coef(self.pred[ci].saturating_mul(self.qt[q][0] as i32));
        }
        let mut k = 1usize;
        while k < 64 {
            let rs = self.huff(true, c.ta as usize)?;
            let r = (rs >> 4) as usize;
            let s = (rs & 15) as u32;
            if s == 0 {
                if r == 15 {
                    k += 16;
                    continue;
                }
                break;
            }
            k += r;
            if k > 63 {
                return Err(Status::Corrupt);
            }
            let v = self.receive_extend(s);
            if need {
                let nat = ZZ[k] as usize;
                if nat >> 3 < nv && nat & 7 < nh {
                    self.blk[nat] = clamp_coef(v.saturating_mul(self.qt[q][nat] as i32));
                }
            }
            k += 1;
        }
        Ok(())
    }

    // ── Scaled IDCT ─────────────────────────────────────────────────────

    /// The block in `blk` onto component `ci`'s tile at (`x0`, `y0`), row
    /// stride `stride`, on the component's `nh × nv` grid.
    fn idct(&mut self, ci: usize, x0: usize, y0: usize, stride: usize) {
        let c = self.comps[ci];
        let (nh, nv) = (c.nh as usize, c.nv as usize);
        if nh == 1 && nv == 1 {
            // DC only: the block mean [T.81 A.3.3].
            let v = ((self.blk[0] + 4) >> 3) + 128;
            self.tile[ci][y0 * stride + x0] = clamp8(v);
            return;
        }
        let basis = |n: usize| -> &'static [i32] {
            match n {
                1 => &IDCT1,
                2 => &IDCT2,
                4 => &IDCT4,
                _ => &IDCT8,
            }
        };
        let th = basis(nh);
        let tv = basis(nv);
        // Rows: tmp[v][x] = Σu Th[x][u]·F[v][u], one fraction bit kept.
        // |F| ≤ 2047, so |Σ| < 2^26 and |tmp| < 2^15.
        let mut tmp = [0i32; 64];
        for v in 0..nv {
            for x in 0..nh {
                let mut s = 0i32;
                for u in 0..nh {
                    s += th[x * nh + u] * self.blk[v * 8 + u];
                }
                tmp[v * 8 + x] = (s + (1 << 10)) >> 11;
            }
        }
        // Columns, the 1/4 and the level shift [T.81 A.3.1]: |Σ| < 2^30.
        for y in 0..nv {
            for x in 0..nh {
                let mut s = 0i32;
                for v in 0..nv {
                    s += tv[y * nv + v] * tmp[v * 8 + x];
                }
                let px = ((s + (1 << 14)) >> 15) + 128;
                self.tile[ci][(y0 + y) * stride + x0 + x] = clamp8(px);
            }
        }
    }

    // ── Colour and horizontal reduction ─────────────────────────────────

    /// Convert the MCU's tile and push its crop pixels into the strip.
    fn horizontal(&mut self, work: &mut Work) {
        if !self.mcu_in_crop() {
            return;
        }
        let i = self.info;
        let n = i.scale as u32;
        let mw = self.h_max as u32 * n;
        let mh = self.v_max as u32 * n;
        let x0 = self.mcu_x as u32 * mw;
        let y0 = self.mcu_y as u32 * mh;
        let sw = (self.src_w as u32 * n).div_ceil(8);
        let sh = (self.src_h as u32 * n).div_ceil(8);
        let (cx, cw) = (i.crop_x as u32, i.crop_w as u32);
        let mono = self.nf == 1;
        let lo = self.band_lo as u32;
        for ty in lo..self.band_hi as u32 {
            let y = y0 + ty;
            if y >= sh || !self.out.row_in_crop(y) {
                continue;
            }
            for tx in 0..mw {
                let x = x0 + tx;
                if x >= sw || x >= cx + cw {
                    break;
                }
                if x < cx {
                    continue;
                }
                let (r, g, b) = if mono {
                    let yv = self.tile[0][(ty * mw + tx) as usize];
                    (yv, yv, yv)
                } else {
                    let mut v = [0u8; 3];
                    for (c, out) in v.iter_mut().enumerate() {
                        // The component's samples across the MCU are `mw`, or
                        // half that when its grid could not be refined.
                        let comp = self.comps[c];
                        let stride = comp.h as u32 * comp.nh as u32;
                        let rows = comp.v as u32 * comp.nv as u32;
                        let sx = if stride < mw { tx >> 1 } else { tx };
                        let sy = if rows < mh { ty >> 1 } else { ty };
                        *out = self.tile[c][(sy * stride + sx) as usize];
                    }
                    if self.rgb {
                        (v[0], v[1], v[2])
                    } else {
                        ycc_to_rgb(v[0], v[1], v[2])
                    }
                };
                self.out.push(work.strip, (ty - lo) as usize, x, [r, g, b]);
            }
        }
    }

    /// The MCU row's band is complete: queue its rows for the vertical
    /// pass.
    fn end_mcu_row(&mut self) {
        let mh = self.info.strip_rows;
        let y0 = self.mcu_y as u32 * mh as u32 + self.band_lo as u32;
        let rows = if self.mcu_y < self.mcu_y_end {
            self.band_hi - self.band_lo
        } else {
            0
        };
        self.out.end_strip(y0, rows);
    }
}

fn clamp_coef(v: i32) -> i32 {
    v.clamp(-2047, 2047)
}

fn clamp8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// Y′CbCr → R′G′B′ [T.871 §7], 16 fraction bits:
/// R = Y + 1.402 Cr′, G = Y − 0.344136 Cb′ − 0.714136 Cr′, B = Y + 1.772 Cb′.
fn ycc_to_rgb(y: u8, cb: u8, cr: u8) -> (u8, u8, u8) {
    let y = (y as i32) << 16;
    let cb = cb as i32 - 128;
    let cr = cr as i32 - 128;
    let r = (y + 91_881 * cr + (1 << 15)) >> 16;
    let g = (y - 22_554 * cb - 46_802 * cr + (1 << 15)) >> 16;
    let b = (y + 116_130 * cb + (1 << 15)) >> 16;
    (clamp8(r), clamp8(g), clamp8(b))
}
