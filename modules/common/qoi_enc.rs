//! QOI encoder, from the `simple_formats` clean room's released specification
//! r01 (`.context/clean_room/simple_formats/`), cited as `[spec r01 §x]`, and
//! the normative QOI 1.0 specification it cites, `[QOI]`.
//!
//! Spec r01 §5.4's step-by-step procedure was redacted at release, so the
//! chunk choice was first written from the released order and tie-breaks
//! (§5.4 notes, D-37, D-38) and the chunk definitions of [QOI]. Released
//! spec r02 restates it (§5.3.1 chunk layouts, §5.4 classification of
//! positions, invariants R and T, and the priority table), and this code
//! matches r02 as written: repeats are runs (invariant R), the index holds
//! leads only (invariant T), and a lead takes the first of INDEX, DIFF,
//! LUMA, RGB, RGBA whose condition holds. Held to the §8.4 vectors byte for
//! byte.
//!
//! One whole frame in, one file out. Units are the header, then one row of
//! pixels each [spec r01 §5.7]; the state carries across rows, so slicing
//! never changes the bytes. Pure, allocation-free, 32-bit arithmetic only.

/// Parameters [spec r01 §5.1].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct QoiParams {
    /// `opaque_alpha = drop`: an all-opaque RGBA8 frame is labelled 3
    /// channels [spec r01 §5.2, D-36].
    pub drop_alpha: bool,
    /// `colorspace = linear` (header byte 13 = 1) [spec r01 §5.1].
    pub linear: bool,
}

impl QoiParams {
    pub const fn defaults() -> Self {
        Self {
            drop_alpha: false,
            linear: false,
        }
    }
}

/// The end marker [spec r01 §5.4; QOI].
const END: [u8; 8] = [0, 0, 0, 0, 0, 0, 0, 1];
/// The longest run one chunk codes [spec r01 §5.4 notes; QOI QOI_OP_RUN].
const RUN_MAX: u32 = 62;

/// Tags [QOI].
const OP_INDEX: u8 = 0x00;
const OP_DIFF: u8 = 0x40;
const OP_LUMA: u8 = 0x80;
const OP_RUN: u8 = 0xC0;
const OP_RGB: u8 = 0xFE;
const OP_RGBA: u8 = 0xFF;

/// The unit buffer a writer of frames up to `max_w` wide needs: a row of
/// `QOI_OP_RGBA` chunks, a run flushed ahead of it, and the end marker
/// [spec r01 §5.5, §5.7].
pub const fn unit_capacity(max_w: u32) -> usize {
    5 * max_w as usize + 1 + END.len() + 14
}

/// The index hash [spec r01 §5.3; QOI].
#[inline]
const fn hash(p: [u8; 4]) -> usize {
    ((3 * p[0] as u32 + 5 * p[1] as u32 + 7 * p[2] as u32 + 11 * p[3] as u32) % 64) as usize
}

/// 8-bit `(r, g, b, a)` of pixel `i` [spec r01 §1.4, D-3; §5.4 "RGB565 input"].
#[inline]
fn rgba(frame: &[u8], rgba_in: bool, i: usize) -> [u8; 4] {
    if rgba_in {
        let p = &frame[i * 4..i * 4 + 4];
        [p[0], p[1], p[2], p[3]]
    } else {
        let u = frame[i * 2] as u32 | (frame[i * 2 + 1] as u32) << 8;
        let (r5, g6, b5) = (u >> 11, (u >> 5) & 63, u & 31);
        [
            ((r5 << 3) | (r5 >> 2)) as u8,
            ((g6 << 2) | (g6 >> 4)) as u8,
            ((b5 << 3) | (b5 >> 2)) as u8,
            255,
        ]
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// The `drop` scan for alpha, one row per unit [spec r01 §5.2, §5.7].
    Scan,
    Header,
    Rows,
    Done,
}

/// One file in progress.
#[derive(Clone, Copy, Debug)]
pub struct QoiWriter {
    p: QoiParams,
    w: u32,
    h: u32,
    rgba_in: bool,
    /// Every pixel scanned so far had alpha 255.
    opaque: bool,
    phase: Phase,
    row: u32,
    prev: [u8; 4],
    index: [[u8; 4]; 64],
    run: u32,
}

impl QoiWriter {
    pub const fn new(p: QoiParams) -> Self {
        Self {
            p,
            w: 0,
            h: 0,
            rgba_in: false,
            opaque: true,
            phase: Phase::Done,
            row: 0,
            prev: [0, 0, 0, 255],
            index: [[0; 4]; 64],
            run: 0,
        }
    }

    /// Start the one frame; the caller has made the checks of [spec r01 §1.4].
    pub fn start(&mut self, w: u32, h: u32, rgba_in: bool) {
        *self = Self::new(self.p);
        self.w = w;
        self.h = h;
        self.rgba_in = rgba_in;
        self.phase = if rgba_in && self.p.drop_alpha {
            Phase::Scan
        } else {
            Phase::Header
        };
    }

    /// Write the next unit into `out` (at least `unit_capacity` bytes) and
    /// return its length (0 for a scan row), or `None` when complete.
    pub fn next_unit(&mut self, frame: &[u8], out: &mut [u8]) -> Option<usize> {
        match self.phase {
            Phase::Scan => {
                let base = (self.row * self.w) as usize;
                for x in 0..self.w as usize {
                    if frame[(base + x) * 4 + 3] != 255 {
                        self.opaque = false;
                    }
                }
                self.row += 1;
                if self.row == self.h || !self.opaque {
                    self.phase = Phase::Header;
                    self.row = 0;
                }
                Some(0)
            }
            Phase::Header => {
                // [spec r01 §5.2]: magic, BE32 width and height, channels,
                // colorspace.
                out[..4].copy_from_slice(b"qoif");
                out[4..8].copy_from_slice(&self.w.to_be_bytes());
                out[8..12].copy_from_slice(&self.h.to_be_bytes());
                // Channels [D-36].
                out[12] = if !self.rgba_in || (self.p.drop_alpha && self.opaque) {
                    3
                } else {
                    4
                };
                out[13] = self.p.linear as u8;
                self.phase = Phase::Rows;
                Some(14)
            }
            Phase::Rows => {
                let n = self.encode_row(frame, out);
                self.row += 1;
                if self.row == self.h {
                    self.phase = Phase::Done;
                }
                Some(n)
            }
            Phase::Done => None,
        }
    }

    /// Code one row's pixels; the last row adds the end marker.
    fn encode_row(&mut self, frame: &[u8], out: &mut [u8]) -> usize {
        let last_row = self.row + 1 == self.h;
        let base = (self.row * self.w) as usize;
        let mut o = 0;
        for x in 0..self.w as usize {
            let px = rgba(frame, self.rgba_in, base + x);
            let last = last_row && x + 1 == self.w as usize;
            // Run first: a pixel equal to the previous one extends the run,
            // and run pixels are not stored in the index [D-37, D-38;
            // spec r02 §5.4 invariants R and T].
            if px == self.prev {
                self.run += 1;
                if self.run == RUN_MAX || last {
                    out[o] = OP_RUN | (self.run - 1) as u8;
                    o += 1;
                    self.run = 0;
                }
                continue;
            }
            if self.run > 0 {
                out[o] = OP_RUN | (self.run - 1) as u8;
                o += 1;
                self.run = 0;
            }
            o += self.code_pixel(px, &mut out[o..]);
            self.prev = px;
        }
        if last_row {
            out[o..o + END.len()].copy_from_slice(&END);
            o += END.len();
        }
        o
    }

    /// One pixel that is not a run: index, then diff, luma, RGB, RGBA, the
    /// shortest first and index before diff at equal length [D-37; spec r02
    /// §5.4 priority table].
    fn code_pixel(&mut self, px: [u8; 4], out: &mut [u8]) -> usize {
        let h = hash(px);
        if self.index[h] == px {
            out[0] = OP_INDEX | h as u8;
            return 1;
        }
        self.index[h] = px;
        if px[3] != self.prev[3] {
            out[..5].copy_from_slice(&[OP_RGBA, px[0], px[1], px[2], px[3]]);
            return 5;
        }
        // Channel differences wrap [QOI QOI_OP_DIFF]: taken as s8.
        let d = |c: usize| px[c].wrapping_sub(self.prev[c]) as i8 as i32;
        let (dr, dg, db) = (d(0), d(1), d(2));
        if (-2..=1).contains(&dr) && (-2..=1).contains(&dg) && (-2..=1).contains(&db) {
            out[0] = OP_DIFF | ((dr + 2) << 4 | (dg + 2) << 2 | (db + 2)) as u8;
            return 1;
        }
        // `dr − dg` and `db − dg` are plain differences [spec r01 §5.4 notes].
        let (dr_dg, db_dg) = (dr - dg, db - dg);
        if (-32..=31).contains(&dg) && (-8..=7).contains(&dr_dg) && (-8..=7).contains(&db_dg) {
            out[0] = OP_LUMA | (dg + 32) as u8;
            out[1] = ((dr_dg + 8) << 4 | (db_dg + 8)) as u8;
            return 2;
        }
        out[..4].copy_from_slice(&[OP_RGB, px[0], px[1], px[2]]);
        4
    }
}
