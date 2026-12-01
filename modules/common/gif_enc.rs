//! GIF89a writer, from the `gif_enc` clean room's released specification r01
//! (`.context/clean_room/gif_enc/`), cited as `[spec r01 §x]`, and the
//! normative GIF89a document it cites, `[GIF89a]`.
//!
//! Whole frames in, one still or animated file out. Work runs in the units of
//! [spec r01 §11.1]: one input row of histogram, one median-cut split, one
//! representative, one row of mapping, a frame header, one rectangle row of
//! LZW codes, a frame close. The bit accumulator and the open sub-block carry
//! across units, so slicing never changes the bytes [spec r01 §11.4]. Pure,
//! allocation-free (the caller lends the large buffers, [`GifBufs`]), integer
//! arithmetic within 32 bits [spec r01 §9.2].
//!
//! Released r02 keeps every r01 decision this file cites, section for
//! section, and every r01 vector; it adds D-42 (size and format from frame 1)
//! and revises D-36 (no accepted frame: no output), which the caller
//! implements. The writer is held to r02's vectors too.

use core::num::NonZeroU32;

/// `palette` [spec r01 §3.1].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Palette {
    /// Per-frame local tables [spec r01 §4.3].
    MedianCut,
    /// The 251-colour fixed palette as the global table [spec r01 §4.2].
    Fixed,
}

/// `dither` [spec r01 §5].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dither {
    None,
    Ordered,
    Fs,
}

/// `transparency` [spec r01 §3.4].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transparency {
    /// Threshold 128 for RGBA8 [D-17].
    Auto,
    Off,
    /// An explicit threshold, 1..=255.
    Threshold(u8),
}

/// `loop` [spec r01 §7.3].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Loop {
    /// A loop block with count 0 iff two or more frames [D-28].
    Auto,
    None,
    Count(u16),
}

/// Parameters [spec r01 §3.1].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GifParams {
    pub palette: Palette,
    /// 2..=256 [spec r01 §3.1].
    pub colours: u16,
    pub dither: Dither,
    pub transparency: Transparency,
    pub looping: Loop,
    pub delay_cs: u16,
    pub interlace: bool,
    pub rect_opt: bool,
}

impl GifParams {
    /// The defaults of [spec r01 §3.1].
    pub const fn defaults() -> Self {
        Self {
            palette: Palette::MedianCut,
            colours: 256,
            dither: Dither::None,
            transparency: Transparency::Auto,
            looping: Loop::Auto,
            delay_cs: 10,
            interlace: false,
            rect_opt: true,
        }
    }

    /// The value checks of [spec r01 §3.2].
    pub const fn valid(&self) -> bool {
        let t_ok = match self.transparency {
            Transparency::Threshold(t) => t >= 1,
            _ => true,
        };
        self.colours >= 2 && self.colours <= 256 && t_ok
    }
}

/// The frame contract of [spec r01 §7.10] was broken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ContractError;

/// Buffers the caller lends, sized by the `*_len` functions for the largest
/// frame it admits [spec r01 §10]. Unused ones may be empty.
pub struct GifBufs<'a> {
    /// The index frame, `W·H` bytes.
    pub index: &'a mut [u8],
    /// The previous displayed frame as RGB, `3·W·H` bytes (`rect_opt`).
    pub prev: &'a mut [u8],
    /// The 5-5-5 histogram, 32768 counters (`median_cut`).
    pub hist: &'a mut [u32],
    /// Floyd–Steinberg error rows, `6·W` (`dither = fs`).
    pub fs: &'a mut [i16],
    /// LZW dictionary keys and codes, `DICT_SLOTS` each.
    pub dict_keys: &'a mut [u32],
    pub dict_codes: &'a mut [u16],
    /// Nearest-colour memo, `2·CACHE_SLOTS` words (`median_cut`).
    pub cache: &'a mut [u32],
}

/// The histogram's bins [spec r01 §4.3.3].
pub const HIST_BINS: usize = 32768;
/// Hash slots for the 4096-entry dictionary [spec r01 §10]: twice the codes,
/// so a probe always ends.
pub const DICT_SLOTS: usize = 8192;
/// Memo slots for nearest-colour answers. A memo only repeats an exact
/// answer of [spec r01 §4.1], so it never changes an index.
pub const CACHE_SLOTS: usize = 4096;

/// The unit buffer a writer of frames up to `max_w` wide needs: the larger
/// of a stream header with its global table and loop block, a frame header
/// with its local table, and one rectangle row of codes with the sub-block
/// length bytes and clears it may carry [spec r01 §6, §7].
pub const fn unit_capacity(max_w: u32) -> usize {
    let row = 2 * max_w as usize + 600;
    if row > 1600 {
        row
    } else {
        1600
    }
}

/// `CC` and the maximum code [spec r01 §6.2].
const MAX_CODE: u32 = 4095;
/// The 255-byte sub-block [spec r01 §6.8].
const BLOCK: usize = 255;

/// The fixed palette's 35 greys [spec r01 §4.2]: gap `k`, step `i`.
const fn grey(k: u32, i: u32) -> u8 {
    (51 * k + (51 * i + 4) / 8) as u8
}

/// 8-bit `(r, g, b, a)` of pixel `i` [spec r01 §2.1, D-2].
#[inline]
fn rgba(frame: &[u8], rgba_in: bool, i: usize) -> [u8; 4] {
    if rgba_in {
        let p = &frame[i * 4..i * 4 + 4];
        [p[0], p[1], p[2], p[3]]
    } else {
        let u = frame[i * 2] as u32 | (frame[i * 2 + 1] as u32) << 8;
        let (r5, g6, b5) = ((u >> 11) & 31, (u >> 5) & 63, u & 31);
        [
            ((r5 << 3) | (r5 >> 2)) as u8,
            ((g6 << 2) | (g6 >> 4)) as u8,
            ((b5 << 3) | (b5 >> 2)) as u8,
            255,
        ]
    }
}

#[inline]
fn sq(d: i32) -> u32 {
    (d * d) as u32
}

/// Squared RGB distance [spec r01 §4.1].
#[inline]
fn dist(c: [u8; 3], p: [u8; 3]) -> u32 {
    sq(c[0] as i32 - p[0] as i32) + sq(c[1] as i32 - p[1] as i32) + sq(c[2] as i32 - p[2] as i32)
}

/// A median-cut box: inclusive bin ranges and population [spec r01 §4.3.4].
#[derive(Clone, Copy, Debug, Default)]
struct BoxN {
    lo: [u8; 3],
    hi: [u8; 3],
    n: u32,
}

impl BoxN {
    fn splittable(&self) -> bool {
        self.hi[0] > self.lo[0] || self.hi[1] > self.lo[1] || self.hi[2] > self.lo[2]
    }
}

/// A scan of a box: the occupied bounds, population and plane populations
/// per axis (r, g, b).
struct Scan {
    lo: [u8; 3],
    hi: [u8; 3],
    n: u32,
    m: [[u32; 32]; 3],
}

#[inline]
fn bin(r5: u32, g5: u32, b5: u32) -> usize {
    ((r5 << 10) | (g5 << 5) | b5) as usize
}

fn scan(hist: &[u32], lo: [u8; 3], hi: [u8; 3]) -> Scan {
    let mut s = Scan {
        lo: [31; 3],
        hi: [0; 3],
        n: 0,
        m: [[0; 32]; 3],
    };
    for r in lo[0] as u32..=hi[0] as u32 {
        for g in lo[1] as u32..=hi[1] as u32 {
            for b in lo[2] as u32..=hi[2] as u32 {
                let c = hist[bin(r, g, b)];
                if c == 0 {
                    continue;
                }
                s.n += c;
                for (axis, v) in [r, g, b].into_iter().enumerate() {
                    s.m[axis][v as usize] += c;
                    s.lo[axis] = s.lo[axis].min(v as u8);
                    s.hi[axis] = s.hi[axis].max(v as u8);
                }
            }
        }
    }
    s
}

/// A box over `[lo, hi]`, shrunk to its occupied bins [spec r01 §4.3.4].
fn shrunk(hist: &[u32], lo: [u8; 3], hi: [u8; 3]) -> BoxN {
    let s = scan(hist, lo, hi);
    BoxN {
        lo: s.lo,
        hi: s.hi,
        n: s.n,
    }
}

/// One channel of a box's representative colour, by the 32-bit method of
/// [spec r01 §4.3.8, D-13]: `S = Σ T_k` without forming `S`.
fn representative(m: &[u32; 32], n: NonZeroU32) -> u8 {
    let nn = n.get();
    let (mut q, mut r) = (0u32, 0u32);
    let mut t = nn; // T_0 = N
    for k in 1..32 {
        t -= m[k - 1]; // T_k: planes with coordinate ≥ k
        r += t;
        if r >= nn {
            r -= nn;
            q += 1;
        }
    }
    (8 * q + 4 + (8 * r + nn / 2) / n) as u8
}

/// The ordered-dither offset [spec r01 §5.2, D-19].
#[inline]
fn bayer_offset(x: u32, y: u32, amp: u32) -> i32 {
    const M: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
    let m = M[(y & 3) as usize][(x & 3) as usize] as u32;
    ((2 * m + 1) * amp / 32) as i32 - (amp / 2) as i32
}

#[inline]
#[expect(
    clippy::manual_clamp,
    reason = "a dithered or error-diffused channel value narrowed to a byte; this sits in the per-pixel remap loop, where `Ord::clamp`'s `min <= max` assertion would bring a panic path into the module that the PIC link cannot resolve"
)]
fn clamp_u8(v: i32) -> u8 {
    v.max(0).min(255) as u8
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// No frame yet, or the last frame is closed: waiting for input.
    Wait,
    /// Histogram and distinct colours, one input row a unit.
    Ingest,
    /// One median-cut split a unit (or the exact shortcut's sort).
    Split,
    /// One box's representative a unit.
    Reps,
    /// Map one row a unit.
    Map,
    /// Frame 1 mapped; waiting to learn whether a frame 2 exists [D-35].
    Defer,
    StreamHeader,
    FrameHeader,
    Code,
    Close,
    Trailer,
    Done,
}

/// One file in progress.
#[derive(Clone, Copy)]
pub struct GifWriter {
    p: GifParams,
    w: u32,
    h: u32,
    rgba_in: bool,
    /// `T` and its threshold [spec r01 §3.4].
    t_on: bool,
    t: u8,
    phase: Phase,
    /// Frames begun so far (frame N is `frames`).
    frames: u32,
    /// A frame arrived while frame 1 was deferred, or input ended then.
    next_waiting: bool,
    ended: bool,
    /// The stream header writes the loop block [spec r01 §7.3].
    loop_block: bool,
    header_done: bool,
    row: u32,

    // ── palette [spec r01 §4] ──
    pal: [[u8; 3]; 256],
    /// Searchable colours `n`.
    n: u32,
    bits: u32,
    tidx: u8,
    // distinct colours of the exact shortcut [D-7]: a set of at most K'+1
    distinct: [u32; 257],
    n_distinct: u32,
    distinct_over: bool,
    dset: [u32; 512],
    boxes: [BoxN; 256],
    n_boxes: u32,

    // ── mapping, rectangle [spec r01 §5, §8] ──
    found: bool,
    min_x: u32,
    min_y: u32,
    max_x: u32,
    max_y: u32,
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,

    // ── LZW and output [spec r01 §6] ──
    m: u32,
    cw: u32,
    next: u32,
    prefix: i32,
    pass: u32,
    acc: u32,
    nbits: u32,
    blk: [u8; BLOCK],
    blk_len: u32,
}

impl GifWriter {
    pub const fn new(p: GifParams) -> Self {
        Self {
            p,
            w: 0,
            h: 0,
            rgba_in: false,
            t_on: false,
            t: 0,
            phase: Phase::Wait,
            frames: 0,
            next_waiting: false,
            ended: false,
            loop_block: false,
            header_done: false,
            row: 0,
            pal: [[0; 3]; 256],
            n: 0,
            bits: 1,
            tidx: 0,
            distinct: [0; 257],
            n_distinct: 0,
            distinct_over: false,
            dset: [0; 512],
            boxes: [BoxN {
                lo: [0; 3],
                hi: [0; 3],
                n: 0,
            }; 256],
            n_boxes: 0,
            found: false,
            min_x: 0,
            min_y: 0,
            max_x: 0,
            max_y: 0,
            rx: 0,
            ry: 0,
            rw: 0,
            rh: 0,
            m: 2,
            cw: 3,
            next: 0,
            prefix: -1,
            pass: 0,
            acc: 0,
            nbits: 0,
            blk: [0; BLOCK],
            blk_len: 0,
        }
    }

    /// Bytes of `index` for frames up to `w`×`h`.
    pub const fn index_len(w: u32, h: u32) -> usize {
        w as usize * h as usize
    }

    /// Bytes of `prev` (needed with `rect_opt`) [spec r01 §10].
    pub const fn prev_len(w: u32, h: u32) -> usize {
        3 * w as usize * h as usize
    }

    /// Error-row entries (needed with `dither = fs`) [spec r01 §5.3].
    pub const fn fs_len(w: u32) -> usize {
        6 * w as usize
    }

    /// The file is complete: the trailer is written.
    pub fn is_done(&self) -> bool {
        self.phase == Phase::Done
    }

    /// A frame has been begun.
    pub fn started(&self) -> bool {
        self.frames > 0
    }

    /// The writer waits for a frame or the end of input.
    pub fn waiting(&self) -> bool {
        matches!(self.phase, Phase::Wait | Phase::Defer)
    }

    /// Begin the next frame, whose pixels the caller keeps valid until the
    /// writer next waits. A frame of another size or format breaks the
    /// stream contract [spec r01 §7.10, D-37]: the caller then ends input.
    pub fn frame(&mut self, w: u32, h: u32, rgba_in: bool) -> Result<(), ContractError> {
        if self.frames > 0 && (w != self.w || h != self.h || rgba_in != self.rgba_in) {
            return Err(ContractError);
        }
        if self.frames == 0 {
            self.w = w;
            self.h = h;
            self.rgba_in = rgba_in;
            // [spec r01 §3.4, D-17]: RGB565 has no transparency.
            (self.t_on, self.t) = match (rgba_in, self.p.transparency) {
                (false, _) | (true, Transparency::Off) => (false, 0),
                (true, Transparency::Auto) => (true, 128),
                (true, Transparency::Threshold(t)) => (true, t),
            };
        }
        if self.phase == Phase::Defer {
            // Frame 2 exists: frame 1 goes out first [D-35].
            self.loop_block = self.p.looping != Loop::None;
            self.next_waiting = true;
            self.phase = Phase::StreamHeader;
            return Ok(());
        }
        self.begin_frame();
        Ok(())
    }

    /// Input has ended: finish the file.
    pub fn end_input(&mut self) {
        self.ended = true;
        match self.phase {
            Phase::Defer => {
                // One frame [spec r01 §7.3]: `auto` writes no loop block.
                self.loop_block = matches!(self.p.looping, Loop::Count(_));
                self.phase = Phase::StreamHeader;
            }
            Phase::Wait if self.frames > 0 => self.phase = Phase::Trailer,
            Phase::Wait => self.phase = Phase::Done,
            _ => {}
        }
    }

    fn begin_frame(&mut self) {
        self.frames += 1;
        self.row = 0;
        self.phase = match self.p.palette {
            Palette::Fixed => Phase::Map,
            Palette::MedianCut => Phase::Ingest,
        };
    }

    /// Write the next unit into `out` (at least `unit_capacity` bytes) and
    /// return its length, or `None` when the writer waits for a frame or the
    /// end of input, or is done.
    pub fn next_unit(&mut self, frame: &[u8], b: &mut GifBufs, out: &mut [u8]) -> Option<usize> {
        match self.phase {
            Phase::Wait | Phase::Defer | Phase::Done => None,
            Phase::Ingest => {
                if self.row == 0 {
                    b.hist[..HIST_BINS].fill(0);
                    self.n_distinct = 0;
                    self.distinct_over = false;
                    self.dset = [0; 512];
                }
                self.ingest_row(frame, b.hist);
                self.row += 1;
                if self.row == self.h {
                    self.row = 0;
                    self.n_boxes = 0;
                    self.phase = Phase::Split;
                }
                Some(0)
            }
            Phase::Split => {
                self.split_unit(b.hist);
                Some(0)
            }
            Phase::Reps => {
                self.rep_unit(b.hist);
                Some(0)
            }
            Phase::Map => {
                if self.row == 0 {
                    self.prepare_map(b);
                }
                self.map_row(frame, b);
                self.row += 1;
                if self.row == self.h {
                    self.finish_map(b.index);
                }
                Some(0)
            }
            Phase::StreamHeader => {
                let n = self.stream_header(out);
                self.header_done = true;
                self.phase = Phase::FrameHeader;
                Some(n)
            }
            Phase::FrameHeader => {
                let n = self.frame_header(b, out);
                self.row = 0;
                self.pass = 0;
                self.phase = Phase::Code;
                Some(n)
            }
            Phase::Code => {
                let n = self.code_row(b, out);
                Some(n)
            }
            Phase::Close => {
                let n = self.close(out);
                if self.next_waiting {
                    // The frame that arrived while frame 1 waited [D-35].
                    self.next_waiting = false;
                    self.begin_frame();
                } else if self.ended {
                    self.phase = Phase::Trailer;
                } else {
                    self.phase = Phase::Wait;
                }
                Some(n)
            }
            Phase::Trailer => {
                out[0] = 0x3B; // [spec r01 §7.8]
                self.phase = Phase::Done;
                Some(1)
            }
        }
    }

    // ── Stage A: ingest [spec r01 §4.3.1–§4.3.3] ────────────────────────

    fn opaque(&self, a: u8) -> bool {
        !self.t_on || a >= self.t
    }

    fn ingest_row(&mut self, frame: &[u8], hist: &mut [u32]) {
        let base = (self.row * self.w) as usize;
        let k = self.k_budget();
        for x in 0..self.w as usize {
            let [r, g, b, a] = rgba(frame, self.rgba_in, base + x);
            if !self.opaque(a) {
                continue;
            }
            hist[bin(r as u32 >> 3, g as u32 >> 3, b as u32 >> 3)] += 1;
            if !self.distinct_over {
                self.track((r as u32) << 16 | (g as u32) << 8 | b as u32, k);
            }
        }
    }

    /// `K'` [spec r01 §3.3].
    fn k_budget(&self) -> u32 {
        self.p.colours as u32 - self.t_on as u32
    }

    /// Track a distinct colour until `K' + 1` are seen [D-7].
    fn track(&mut self, c: u32, k: u32) {
        let key = c + 1;
        let mut i = (key.wrapping_mul(0x9E37_79B1) >> 23) as usize;
        loop {
            let e = self.dset[i];
            if e == key {
                return;
            }
            if e == 0 {
                self.dset[i] = key;
                self.distinct[self.n_distinct as usize] = c;
                self.n_distinct += 1;
                if self.n_distinct > k {
                    self.distinct_over = true;
                }
                return;
            }
            i = (i + 1) & 511;
        }
    }

    // ── Stage B: palette [spec r01 §4.3] ─────────────────────────────────

    fn split_unit(&mut self, hist: &[u32]) {
        if !self.distinct_over {
            // The exact shortcut: the colours sorted by packed RGB [D-7].
            let n = self.n_distinct as usize;
            let d = &mut self.distinct[..n];
            // Insertion sort: at most 256 keys, and no panic path for the
            // PIC link (`core`'s sorts carry one).
            for i in 1..n {
                let mut j = i;
                while j > 0 && d[j - 1] > d[j] {
                    d.swap(j - 1, j);
                    j -= 1;
                }
            }
            for (i, &c) in d.iter().enumerate() {
                self.pal[i] = [(c >> 16) as u8, (c >> 8) as u8, c as u8];
            }
            self.n = n as u32;
            self.phase = Phase::Map;
            return;
        }
        if self.n_boxes == 0 {
            // The full range, shrunk [spec r01 §4.3.4].
            self.boxes[0] = shrunk(hist, [0; 3], [31; 3]);
            self.n_boxes = 1;
        }
        // [spec r01 §4.3.5, D-9]: the most populous splittable box, the
        // earliest on ties.
        let k = self.k_budget();
        let mut pick: Option<usize> = None;
        if self.n_boxes < k {
            for i in 0..self.n_boxes as usize {
                let bx = &self.boxes[i];
                if bx.splittable() && pick.is_none_or(|p| bx.n > self.boxes[p].n) {
                    pick = Some(i);
                }
            }
        }
        let Some(i) = pick else {
            self.row = 0;
            self.phase = Phase::Reps;
            return;
        };
        let bx = self.boxes[i];
        // [D-10]: the longest extent, ties g, then r, then b.
        let ext = |a: usize| bx.hi[a] - bx.lo[a];
        let mut axis = 1;
        for a in [0, 2] {
            if ext(a) > ext(axis) {
                axis = a;
            }
        }
        // [D-11]: the first plane where twice the cumulative count reaches N.
        let s = scan(hist, bx.lo, bx.hi);
        let (lo, hi) = (bx.lo[axis], bx.hi[axis]);
        let mut split = hi - 1;
        let mut cum = 0u32;
        for v in lo..hi {
            cum += s.m[axis][v as usize];
            if 2 * cum >= bx.n {
                split = v;
                break;
            }
        }
        let mut lower_hi = bx.hi;
        lower_hi[axis] = split;
        let mut upper_lo = bx.lo;
        upper_lo[axis] = split + 1;
        self.boxes[i] = shrunk(hist, bx.lo, lower_hi);
        self.boxes[self.n_boxes as usize] = shrunk(hist, upper_lo, bx.hi);
        self.n_boxes += 1;
    }

    fn rep_unit(&mut self, hist: &[u32]) {
        let i = self.row as usize;
        if i < self.n_boxes as usize {
            let bx = self.boxes[i];
            let s = scan(hist, bx.lo, bx.hi);
            // A box is never empty [spec r01 §4.3.7].
            let n = NonZeroU32::new(s.n).unwrap_or(NonZeroU32::MIN);
            self.pal[i] = [
                representative(&s.m[0], n),
                representative(&s.m[1], n),
                representative(&s.m[2], n),
            ];
            self.row += 1;
        }
        if self.row as usize >= self.n_boxes as usize {
            // [D-14]: the list order.
            self.n = self.n_boxes;
            self.row = 0;
            self.phase = Phase::Map;
        }
    }

    // ── Stage C: map [spec r01 §5, §8] ───────────────────────────────────

    fn prepare_map(&mut self, b: &mut GifBufs) {
        if self.p.palette == Palette::Fixed {
            // [spec r01 §4.2, D-4]: the cube, the greys, then padding.
            self.pal = [[0; 3]; 256];
            for i in 0..216u32 {
                let (r, g, bl) = (i / 36, (i / 6) % 6, i % 6);
                self.pal[i as usize] = [(51 * r) as u8, (51 * g) as u8, (51 * bl) as u8];
            }
            for k in 0..5u32 {
                for i in 1..8u32 {
                    let v = grey(k, i);
                    self.pal[(216 + 7 * k + i - 1) as usize] = [v, v, v];
                }
            }
            self.n = 251;
            self.bits = 8;
            self.tidx = 255;
        } else {
            for e in self.pal[self.n as usize..].iter_mut() {
                *e = [0; 3];
            }
            // [spec r01 §4.5, D-16], [D-18].
            let need = self.n + self.t_on as u32;
            self.bits = 1;
            while (1u32 << self.bits) < need {
                self.bits += 1;
            }
            self.tidx = self.n as u8;
            b.cache[..2 * CACHE_SLOTS].fill(0);
        }
        if !self.t_on {
            self.tidx = 0;
        }
        if self.p.dither == Dither::Fs {
            b.fs[..Self::fs_len(self.w)].fill(0);
        }
        self.found = false;
    }

    /// The exact shortcut maps without dither [D-21].
    fn exact(&self) -> bool {
        self.p.palette == Palette::MedianCut && !self.distinct_over
    }

    /// The nearest palette index [spec r01 §4.1, D-15].
    fn nearest(&self, c: [u8; 3], cache: &mut [u32]) -> u8 {
        if self.p.palette == Palette::Fixed {
            return self.nearest_fixed(c);
        }
        let key = (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32 | 1 << 24;
        let slot = ((key.wrapping_mul(0x9E37_79B1) >> 20) as usize) & (CACHE_SLOTS - 1);
        if cache[2 * slot] == key {
            return cache[2 * slot + 1] as u8;
        }
        let mut best = 0;
        let mut bd = u32::MAX;
        for (i, &p) in self.pal[..self.n as usize].iter().enumerate() {
            let d = dist(c, p);
            if d < bd {
                bd = d;
                best = i;
            }
        }
        cache[2 * slot] = key;
        cache[2 * slot + 1] = best as u32;
        best as u8
    }

    /// [spec r01 §4.2], the informative acceleration: the nearest cube entry
    /// per channel (levels 51 apart: no ties), then the greys, which win
    /// only when strictly nearer (cube indices are lower).
    fn nearest_fixed(&self, c: [u8; 3]) -> u8 {
        let l = |v: u8| (v as u32 + 25) / 51;
        let (lr, lg, lb) = (l(c[0]), l(c[1]), l(c[2]));
        let cube = [(51 * lr) as u8, (51 * lg) as u8, (51 * lb) as u8];
        let mut best = (36 * lr + 6 * lg + lb) as u8;
        let mut bd = dist(c, cube);
        for i in 216..251 {
            let d = dist(c, self.pal[i]);
            if d < bd {
                bd = d;
                best = i as u8;
            }
        }
        best
    }

    fn map_row(&mut self, frame: &[u8], b: &mut GifBufs) {
        let (w, y) = (self.w as usize, self.row);
        let base = y as usize * w;
        let exact = self.exact();
        let dither = if exact { Dither::None } else { self.p.dither };
        let amp = if self.p.palette == Palette::Fixed {
            51
        } else {
            32
        };
        // FS stores: rows alternate between the two halves [spec r01 §5.3].
        let (cur_at, next_at) = if y & 1 == 0 { (0, 3 * w) } else { (3 * w, 0) };
        let reverse = dither == Dither::Fs && y & 1 == 1;
        for step in 0..w {
            let x = if reverse { w - 1 - step } else { step };
            let [r, g, bl, a] = rgba(frame, self.rgba_in, base + x);
            let idx = if !self.opaque(a) {
                self.tidx
            } else {
                let c = [r, g, bl];
                match dither {
                    Dither::None => self.nearest(c, b.cache),
                    Dither::Ordered => {
                        let o = bayer_offset(x as u32, y, amp);
                        let c2 = [
                            clamp_u8(r as i32 + o),
                            clamp_u8(g as i32 + o),
                            clamp_u8(bl as i32 + o),
                        ];
                        self.nearest(c2, b.cache)
                    }
                    Dither::Fs => {
                        let mut c2 = [0u8; 3];
                        for ch in 0..3 {
                            let e = b.fs[cur_at + 3 * x + ch] as i32;
                            c2[ch] = clamp_u8(c[ch] as i32 + ((e + 8) >> 4));
                        }
                        let k = self.nearest(c2, b.cache);
                        let pk = self.pal[k as usize];
                        // [D-20]: 7 ahead, 3 behind-below, 5 below, 1
                        // ahead-below; off-frame targets dropped.
                        let ahead = if reverse {
                            x.checked_sub(1)
                        } else {
                            Some(x + 1)
                        };
                        let behind = if reverse {
                            Some(x + 1)
                        } else {
                            x.checked_sub(1)
                        };
                        let last_row = y + 1 == self.h;
                        for ch in 0..3 {
                            let e = c2[ch] as i32 - pk[ch] as i32;
                            if let Some(ax) = ahead.filter(|&v| v < w) {
                                b.fs[cur_at + 3 * ax + ch] += (7 * e) as i16;
                            }
                            if !last_row {
                                if let Some(bx) = behind.filter(|&v| v < w) {
                                    b.fs[next_at + 3 * bx + ch] += (3 * e) as i16;
                                }
                                b.fs[next_at + 3 * x + ch] += (5 * e) as i16;
                                if let Some(ax) = ahead.filter(|&v| v < w) {
                                    b.fs[next_at + 3 * ax + ch] += e as i16;
                                }
                            }
                        }
                        k
                    }
                }
            };
            b.index[base + x] = idx;
            self.track_rect(x as u32, y, idx, a, b.prev);
        }
        if dither == Dither::Fs {
            // This row's store becomes the row after next's, zeroed.
            b.fs[cur_at..cur_at + 3 * w].fill(0);
        }
    }

    /// Grow the change rectangle [spec r01 §8.3, §8.4].
    fn track_rect(&mut self, x: u32, y: u32, idx: u8, a: u8, prev: &mut [u8]) {
        if !self.p.rect_opt {
            return;
        }
        let changed = if self.t_on {
            // Before every frame the canvas is transparent [D-30].
            self.opaque(a)
        } else {
            // Compare displayed colours with the canvas [D-31].
            let i = 3 * (y * self.w + x) as usize;
            let c = self.pal[idx as usize];
            let changed = prev[i..i + 3] != c;
            prev[i..i + 3].copy_from_slice(&c);
            changed
        };
        if !changed {
            return;
        }
        if !self.found {
            self.found = true;
            (self.min_x, self.max_x, self.min_y, self.max_y) = (x, x, y, y);
        } else {
            self.min_x = self.min_x.min(x);
            self.max_x = self.max_x.max(x);
            self.min_y = self.min_y.min(y);
            self.max_y = self.max_y.max(y);
        }
    }

    fn finish_map(&mut self, _index: &[u8]) {
        // [spec r01 §8.3–§8.5, D-32, D-33].
        (self.rx, self.ry, self.rw, self.rh) = if !self.p.rect_opt || self.frames == 1 {
            (0, 0, self.w, self.h)
        } else if self.found {
            (
                self.min_x,
                self.min_y,
                self.max_x - self.min_x + 1,
                self.max_y - self.min_y + 1,
            )
        } else {
            (0, 0, 1, 1)
        };
        self.row = 0;
        self.phase = if self.header_done {
            Phase::FrameHeader
        } else if self.p.looping == Loop::Auto && !self.ended {
            // [D-35]: wait for frame 2 or the end of input.
            Phase::Defer
        } else {
            self.loop_block =
                self.p.looping != Loop::None && (self.p.looping != Loop::Auto || self.next_waiting);
            Phase::StreamHeader
        };
    }

    // ── Stream and frame headers [spec r01 §7] ───────────────────────────

    fn stream_header(&self, out: &mut [u8]) -> usize {
        let fixed = self.p.palette == Palette::Fixed;
        out[..6].copy_from_slice(b"GIF89a");
        out[6..8].copy_from_slice(&(self.w as u16).to_le_bytes());
        out[8..10].copy_from_slice(&(self.h as u16).to_le_bytes());
        out[10] = if fixed { 0xF7 } else { 0x70 }; // [D-38]
        out[11] = 0;
        out[12] = 0;
        let mut o = 13;
        if fixed {
            // [spec r01 §7.2]: the fixed palette's 256 entries.
            let pal = self.fixed_table();
            for c in pal.iter() {
                out[o..o + 3].copy_from_slice(c);
                o += 3;
            }
        }
        if self.loop_block {
            // [spec r01 §7.3, D-27].
            let count = match self.p.looping {
                Loop::Count(c) => c,
                _ => 0,
            };
            out[o..o + 16].copy_from_slice(b"\x21\xFF\x0BNETSCAPE2.0\x03\x01");
            out[o + 16..o + 18].copy_from_slice(&count.to_le_bytes());
            out[o + 18] = 0;
            o += 19;
        }
        o
    }

    /// The fixed palette with padding [spec r01 §4.2]. Mapping has built it
    /// into `pal` before any header is written.
    fn fixed_table(&self) -> [[u8; 3]; 256] {
        self.pal
    }

    fn frame_header(&mut self, b: &mut GifBufs, out: &mut [u8]) -> usize {
        // [spec r01 §7.4, D-29, D-30].
        let disposal: u8 = if self.t_on { 2 } else { 1 };
        let delay = self.p.delay_cs.to_le_bytes();
        out[..8].copy_from_slice(&[
            0x21,
            0xF9,
            0x04,
            disposal << 2 | self.t_on as u8,
            delay[0],
            delay[1],
            self.tidx,
            0,
        ]);
        // [spec r01 §7.5].
        let local = self.p.palette == Palette::MedianCut;
        out[8] = 0x2C;
        out[9..11].copy_from_slice(&(self.rx as u16).to_le_bytes());
        out[11..13].copy_from_slice(&(self.ry as u16).to_le_bytes());
        out[13..15].copy_from_slice(&(self.rw as u16).to_le_bytes());
        out[15..17].copy_from_slice(&(self.rh as u16).to_le_bytes());
        out[17] = if local {
            0x80 | (self.bits - 1) as u8
        } else {
            0
        } | if self.p.interlace { 0x40 } else { 0 };
        let mut o = 18;
        if local {
            // [spec r01 §7.6]: `2^bits` entries, padding black.
            for c in self.pal[..1 << self.bits].iter() {
                out[o..o + 3].copy_from_slice(c);
                o += 3;
            }
        }
        // [spec r01 §6.1, D-22]: the minimum code size, then the first clear.
        self.m = self.bits.max(2);
        out[o] = self.m as u8;
        o += 1;
        self.acc = 0;
        self.nbits = 0;
        self.blk_len = 0;
        self.prefix = -1;
        self.reset_dict(b);
        self.put_code(1 << self.m, out, &mut o);
        o
    }

    // ── LZW [spec r01 §6] ────────────────────────────────────────────────

    fn reset_dict(&mut self, b: &mut GifBufs) {
        b.dict_keys[..DICT_SLOTS].fill(0);
        self.next = (1 << self.m) + 2;
        self.cw = self.m + 1;
    }

    /// The rectangle's row `self.row` in coding order: natural, or the four
    /// interlace passes [spec r01 §6.9].
    fn coded_row(&mut self) -> Option<u32> {
        if !self.p.interlace {
            return (self.row < self.rh).then_some(self.row);
        }
        const START: [u32; 4] = [0, 4, 2, 1];
        const STEP: [u32; 4] = [8, 8, 4, 2];
        while self.pass < 4 {
            let r = START[self.pass as usize] + self.row * STEP[self.pass as usize];
            if r < self.rh {
                return Some(r);
            }
            self.pass += 1;
            self.row = 0;
        }
        None
    }

    fn code_row(&mut self, b: &mut GifBufs, out: &mut [u8]) -> usize {
        let mut o = 0;
        let Some(r) = self.coded_row() else {
            self.phase = Phase::Close;
            return 0;
        };
        let y = self.ry + r;
        let base = (y * self.w + self.rx) as usize;
        let cc = 1u32 << self.m;
        for x in 0..self.rw as usize {
            let k = b.index[base + x] as u32;
            if self.prefix < 0 {
                self.prefix = k as i32;
                continue;
            }
            let key = (self.prefix as u32) << 8 | k;
            if let Some(code) = Self::lookup(b, key) {
                self.prefix = code as i32;
                continue;
            }
            self.put_code(self.prefix as u32, out, &mut o);
            Self::insert(b, key, self.next as u16);
            self.next += 1;
            // [D-23]: widen once code 2^w has been assigned.
            if self.next > 1 << self.cw && self.cw < 12 {
                self.cw += 1;
            }
            // [D-24]: clear as soon as code 4095 is assigned.
            if self.next == MAX_CODE + 1 {
                self.put_code(cc, out, &mut o);
                self.reset_dict(b);
            }
            self.prefix = k as i32;
        }
        self.row += 1;
        o
    }

    fn close(&mut self, out: &mut [u8]) -> usize {
        let mut o = 0;
        // [spec r01 §6.3, §6.6, D-25].
        self.put_code(self.prefix as u32, out, &mut o);
        if self.next == 1 << self.cw && self.cw < 12 {
            self.cw += 1;
        }
        self.put_code((1 << self.m) + 1, out, &mut o);
        // [spec r01 §6.7]: zero-padded last byte.
        if self.nbits > 0 {
            self.put_byte(self.acc as u8, out, &mut o);
            self.acc = 0;
            self.nbits = 0;
        }
        // [spec r01 §6.8]: the last sub-block, then the terminator.
        if self.blk_len > 0 {
            let n = self.blk_len as usize;
            out[o] = n as u8;
            out[o + 1..o + 1 + n].copy_from_slice(&self.blk[..n]);
            o += 1 + n;
            self.blk_len = 0;
        }
        out[o] = 0;
        o + 1
    }

    fn slot(key: u32) -> usize {
        (key.wrapping_mul(0x9E37_79B1) >> 19) as usize & (DICT_SLOTS - 1)
    }

    fn lookup(b: &GifBufs, key: u32) -> Option<u16> {
        let k = key + 1;
        let mut i = Self::slot(key);
        loop {
            let e = b.dict_keys[i];
            if e == k {
                return Some(b.dict_codes[i]);
            }
            if e == 0 {
                return None;
            }
            i = (i + 1) & (DICT_SLOTS - 1);
        }
    }

    fn insert(b: &mut GifBufs, key: u32, code: u16) {
        let mut i = Self::slot(key);
        while b.dict_keys[i] != 0 {
            i = (i + 1) & (DICT_SLOTS - 1);
        }
        b.dict_keys[i] = key + 1;
        b.dict_codes[i] = code;
    }

    /// Pack a code least-significant bit first [spec r01 §6.7].
    fn put_code(&mut self, code: u32, out: &mut [u8], o: &mut usize) {
        self.acc |= code << self.nbits;
        self.nbits += self.cw;
        while self.nbits >= 8 {
            self.put_byte(self.acc as u8, out, o);
            self.acc >>= 8;
            self.nbits -= 8;
        }
    }

    /// Add a byte to the open sub-block; a full one goes out [D-26].
    fn put_byte(&mut self, v: u8, out: &mut [u8], o: &mut usize) {
        self.blk[self.blk_len as usize] = v;
        self.blk_len += 1;
        if self.blk_len as usize == BLOCK {
            out[*o] = BLOCK as u8;
            out[*o + 1..*o + 1 + BLOCK].copy_from_slice(&self.blk);
            *o += 1 + BLOCK;
            self.blk_len = 0;
        }
    }
}
