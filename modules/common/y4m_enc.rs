//! Y4M (YUV4MPEG2) writer, from the `simple_formats` clean room's released
//! specification r01 (`.context/clean_room/simple_formats/`), cited as
//! `[spec r01 §x]`.
//!
//! Whole frames in, one stream out: the stream header before the first frame,
//! then per frame a `FRAME` line and the Y′, Cb and Cr planes. RGB is
//! converted with the normative 16.16 coefficient tables [spec r01 §4.4] and
//! chroma is filtered and sited per [spec r01 §4.5]. The frame stays readable
//! while it is written, so chroma rows are computed from it after the Y plane
//! and no chroma plane is held [spec r01 §4.9]. Units are a header, the
//! `FRAME` line, and one plane row each. Pure, allocation-free, integer-only,
//! no value wider than 32 bits [spec r01 §7.4].

/// Chroma format and siting [spec r01 §4.1, §4.5].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Chroma {
    C420Jpeg,
    C420Mpeg2,
    C422,
    C444,
}

/// Parameters [spec r01 §4.1].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Y4mParams {
    pub fps_num: u32,
    pub fps_den: u32,
    pub sar_num: u32,
    pub sar_den: u32,
    pub chroma: Chroma,
    /// `bt709` rather than `bt601` [spec r01 §4.4].
    pub bt709: bool,
    /// `full` rather than `limited` range [spec r01 §4.4, D-31].
    pub full: bool,
    /// When the stream header states the range [spec r02 §4.1, §4.6, D-44].
    pub range_tag: RangeTag,
}

/// `range_tag` [spec r02 §4.1, §4.6, D-44].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RangeTag {
    /// `XCOLORRANGE=FULL` for `range = full` only (the default).
    FullOnly,
    /// `XCOLORRANGE=FULL` or `XCOLORRANGE=LIMITED`, always.
    Always,
    /// Never: r01's bytes.
    None,
}

impl Y4mParams {
    pub const fn defaults() -> Self {
        Self {
            fps_num: 30,
            fps_den: 1,
            sar_num: 1,
            sar_den: 1,
            chroma: Chroma::C420Jpeg,
            bt709: false,
            full: false,
            range_tag: RangeTag::FullOnly,
        }
    }

    /// `E_PARAM` [spec r01 §4.1]: rates 1 to 2^31 − 1, aspect 0 to 2^31 − 1,
    /// and not exactly one aspect term 0.
    pub const fn valid(&self) -> bool {
        const MAX: u32 = 0x7FFF_FFFF;
        self.fps_num >= 1
            && self.fps_num <= MAX
            && self.fps_den >= 1
            && self.fps_den <= MAX
            && self.sar_num <= MAX
            && self.sar_den <= MAX
            && ((self.sar_num == 0) == (self.sar_den == 0))
    }
}

/// The unit buffer for frames up to `max_w` wide: the larger of the stream
/// header (at most 96 bytes [spec r01 §4.9]) and one luma row.
pub const fn unit_capacity(max_w: u32) -> usize {
    // The stream header is at most 103 bytes [spec r02 §4.9].
    if max_w as usize > 112 {
        max_w as usize
    } else {
        112
    }
}

/// One coefficient row and offset [spec r01 §4.4 table].
struct Coeffs {
    y: [i32; 3],
    cb: [i32; 3],
    cr: [i32; 3],
    y_off: i32,
}

/// The normative 16.16 tables [spec r01 §4.4, D-32].
const fn coeffs(bt709: bool, full: bool) -> Coeffs {
    match (bt709, full) {
        (false, false) => Coeffs {
            y: [16_829, 33_039, 6_416],
            cb: [-9_714, -19_071, 28_785],
            cr: [28_784, -24_103, -4_681],
            y_off: 16,
        },
        (false, true) => Coeffs {
            y: [19_595, 38_470, 7_471],
            cb: [-11_058, -21_710, 32_768],
            cr: [32_768, -27_439, -5_329],
            y_off: 0,
        },
        (true, false) => Coeffs {
            y: [11_966, 40_254, 4_064],
            cb: [-6_596, -22_189, 28_785],
            cr: [28_784, -26_145, -2_639],
            y_off: 16,
        },
        (true, true) => Coeffs {
            y: [13_933, 46_871, 4_732],
            cb: [-7_509, -25_259, 32_768],
            cr: [32_768, -29_763, -3_005],
            y_off: 0,
        },
    }
}

/// `clamp(v)` to 0 … 255 [spec r01 §4.4].
#[inline]
const fn clamp(v: i32) -> u8 {
    if v < 0 {
        0
    } else if v > 255 {
        255
    } else {
        v as u8
    }
}

/// 8-bit `(r, g, b)` of pixel `i`; alpha is dropped [spec r01 §1.4, D-3, D-34].
#[inline]
fn rgb(frame: &[u8], rgba_in: bool, i: usize) -> [i32; 3] {
    if rgba_in {
        let p = &frame[i * 4..i * 4 + 3];
        [p[0] as i32, p[1] as i32, p[2] as i32]
    } else {
        let u = frame[i * 2] as u32 | (frame[i * 2 + 1] as u32) << 8;
        let (r5, g6, b5) = (u >> 11, (u >> 5) & 63, u & 31);
        [
            ((r5 << 3) | (r5 >> 2)) as i32,
            ((g6 << 2) | (g6 >> 4)) as i32,
            ((b5 << 3) | (b5 >> 2)) as i32,
        ]
    }
}

/// Chroma taps `(dx, dy, weight)` and `w` per format [spec r01 §4.5, D-33].
fn taps(c: Chroma) -> (&'static [(i32, i32, i32)], u32) {
    match c {
        Chroma::C444 => (&[(0, 0, 1)], 0),
        Chroma::C422 => (&[(-1, 0, 1), (0, 0, 2), (1, 0, 1)], 2),
        Chroma::C420Jpeg => (&[(0, 0, 1), (1, 0, 1), (0, 1, 1), (1, 1, 1)], 2),
        Chroma::C420Mpeg2 => (
            &[
                (-1, 0, 1),
                (0, 0, 2),
                (1, 0, 1),
                (-1, 1, 1),
                (0, 1, 2),
                (1, 1, 1),
            ],
            3,
        ),
    }
}

/// Chroma plane size `(Cw, Ch)` [spec r01 §4.3, D-29].
pub const fn chroma_size(c: Chroma, w: u32, h: u32) -> (u32, u32) {
    match c {
        Chroma::C444 => (w, h),
        Chroma::C422 => (w.div_ceil(2), h),
        Chroma::C420Jpeg | Chroma::C420Mpeg2 => (w.div_ceil(2), h.div_ceil(2)),
    }
}

/// Decimal ASCII, no sign, no leading zeros [spec r01 §4.2].
fn put_dec(out: &mut [u8], mut o: usize, v: u32) -> usize {
    let mut digits = [0u8; 10];
    let mut n = 0;
    let mut v2 = v;
    loop {
        digits[n] = b'0' + (v2 % 10) as u8;
        n += 1;
        v2 /= 10;
        if v2 == 0 {
            break;
        }
    }
    while n > 0 {
        n -= 1;
        out[o] = digits[n];
        o += 1;
    }
    o
}

fn put(out: &mut [u8], o: usize, s: &[u8]) -> usize {
    out[o..o + s.len()].copy_from_slice(s);
    o + s.len()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Unit {
    Header,
    Frame,
    Luma(u32),
    Cb(u32),
    Cr(u32),
    Done,
}

/// The stream in progress.
#[derive(Clone, Copy, Debug)]
pub struct Y4mWriter {
    p: Y4mParams,
    w: u32,
    h: u32,
    rgba_in: bool,
    header_written: bool,
    unit: Unit,
}

impl Y4mWriter {
    pub const fn new(p: Y4mParams) -> Self {
        Self {
            p,
            w: 0,
            h: 0,
            rgba_in: false,
            header_written: false,
            unit: Unit::Done,
        }
    }

    /// Start a frame; the caller has made the checks of [spec r01 §1.4],
    /// including the surface staying that of the first frame.
    pub fn start(&mut self, w: u32, h: u32, rgba_in: bool) {
        self.w = w;
        self.h = h;
        self.rgba_in = rgba_in;
        self.unit = if self.header_written {
            Unit::Frame
        } else {
            Unit::Header
        };
    }

    /// Frames already begun: the stream header is out.
    pub const fn started(&self) -> bool {
        self.header_written
    }

    /// Write the frame's next unit into `out` (at least `unit_capacity`
    /// bytes) and return its length, or `None` when the frame is complete.
    pub fn next_unit(&mut self, frame: &[u8], out: &mut [u8]) -> Option<usize> {
        let (_, ch) = chroma_size(self.p.chroma, self.w, self.h);
        let (n, next) = match self.unit {
            Unit::Header => {
                self.header_written = true;
                (self.header(out), Unit::Frame)
            }
            // A frame header with no tags [spec r01 §4.3, D-28].
            Unit::Frame => (put(out, 0, b"FRAME\n"), Unit::Luma(0)),
            Unit::Luma(y) => {
                let n = self.luma_row(frame, out, y);
                (
                    n,
                    if y + 1 < self.h {
                        Unit::Luma(y + 1)
                    } else {
                        Unit::Cb(0)
                    },
                )
            }
            Unit::Cb(j) => {
                let n = self.chroma_row(frame, out, j, false);
                (
                    n,
                    if j + 1 < ch {
                        Unit::Cb(j + 1)
                    } else {
                        Unit::Cr(0)
                    },
                )
            }
            Unit::Cr(j) => {
                let n = self.chroma_row(frame, out, j, true);
                (
                    n,
                    if j + 1 < ch {
                        Unit::Cr(j + 1)
                    } else {
                        Unit::Done
                    },
                )
            }
            Unit::Done => return None,
        };
        self.unit = next;
        Some(n)
    }

    /// The stream header [spec r01 §4.2, D-28; spec r02 §4.2].
    fn header(&self, out: &mut [u8]) -> usize {
        let p = &self.p;
        let mut o = put(out, 0, b"YUV4MPEG2 W");
        o = put_dec(out, o, self.w);
        o = put(out, o, b" H");
        o = put_dec(out, o, self.h);
        o = put(out, o, b" F");
        o = put_dec(out, o, p.fps_num);
        o = put(out, o, b":");
        o = put_dec(out, o, p.fps_den);
        o = put(out, o, b" Ip A");
        o = put_dec(out, o, p.sar_num);
        o = put(out, o, b":");
        o = put_dec(out, o, p.sar_den);
        o = put(out, o, b" C");
        // Each arm writes its own literal: a `match` that returned the
        // literal would lower to a table of absolute pointers, which a
        // position-independent module cannot hold.
        o = match p.chroma {
            Chroma::C420Jpeg => put(out, o, b"420jpeg"),
            Chroma::C420Mpeg2 => put(out, o, b"420mpeg2"),
            Chroma::C422 => put(out, o, b"422"),
            Chroma::C444 => put(out, o, b"444"),
        };
        // The range tag, last before `0a` [spec r02 §4.2, §4.6, D-44].
        o = match (p.range_tag, p.full) {
            (RangeTag::None, _) | (RangeTag::FullOnly, false) => o,
            (_, true) => put(out, o, b" XCOLORRANGE=FULL"),
            (RangeTag::Always, false) => put(out, o, b" XCOLORRANGE=LIMITED"),
        };
        put(out, o, b"\n")
    }

    /// Luma row `y` [spec r01 §4.4 "Luma"].
    fn luma_row(&self, frame: &[u8], out: &mut [u8], y: u32) -> usize {
        let k = coeffs(self.p.bt709, self.p.full);
        let base = (y * self.w) as usize;
        for (x, o) in out[..self.w as usize].iter_mut().enumerate() {
            let [r, g, b] = rgb(frame, self.rgba_in, base + x);
            let v = k.y[0] * r + k.y[1] * g + k.y[2] * b + (k.y_off << 16) + 32768;
            *o = clamp(v >> 16);
        }
        self.w as usize
    }

    /// Chroma row `j` of Cb (or Cr) [spec r01 §4.4 "Chroma", §4.5].
    fn chroma_row(&self, frame: &[u8], out: &mut [u8], j: u32, cr: bool) -> usize {
        let k = coeffs(self.p.bt709, self.p.full);
        let c = if cr { k.cr } else { k.cb };
        let (cw, _) = chroma_size(self.p.chroma, self.w, self.h);
        let (taps, w) = taps(self.p.chroma);
        // Anchors: `(i, j)` for 444, else `(2i, j)` or `(2i, 2j)`.
        let (sx, sy) = match self.p.chroma {
            Chroma::C444 => (1, 1),
            Chroma::C422 => (2, 1),
            Chroma::C420Jpeg | Chroma::C420Mpeg2 => (2, 2),
        };
        let (wm, hm) = (self.w as i32 - 1, self.h as i32 - 1);
        let round = (128 << (16 + w)) + (1 << (15 + w));
        for i in 0..cw {
            let (ax, ay) = ((i * sx) as i32, (j * sy) as i32);
            let mut sum = 0i32;
            for &(dx, dy, wt) in taps {
                // Edge replication [spec r01 §4.5].
                // (`min`/`max`, not `clamp`: no assertion path to link.)
                let x = (ax + dx).max(0).min(wm);
                let y = (ay + dy).max(0).min(hm);
                let [r, g, b] = rgb(frame, self.rgba_in, (y * self.w as i32 + x) as usize);
                sum += wt * (c[0] * r + c[1] * g + c[2] * b);
            }
            out[i as usize] = clamp((sum + round) >> (16 + w));
        }
        cw as usize
    }
}
