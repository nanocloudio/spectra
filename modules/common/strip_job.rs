//! Strip picture job: one picture, from the bytes of its source to raster
//! regions, under a Truffle RFC 0010 recipe. A pure, allocation-free core.
//!
//! It is the format-free half of the `strip_image` module: the module owns
//! the channels and the store, and this core owns everything between them,
//! so the whole job runs on a host against an in-memory source and sink.
//!
//! # Records
//!
//! A **job** names a byte range of a `storage.object` key and a recipe (all
//! integers little-endian):
//!
//! ```text
//!   [0..4]    magic      JOB_MAGIC "SIJ1"
//!   [4..8]    job_id     u32, echoed in the result
//!   [8..24]   recipe     16 bytes, RFC 0010 Appendix B.2
//!   [24..32]  offset     u64, the picture's first byte in the object
//!   [32..36]  length     u32, the picture's bytes; 0 = to the object's end
//!   [36..38]  key_len    u16, 1..=MAX_KEY
//!   [38..]    key        key_len bytes
//! ```
//!
//! A **result** follows every job, after its last region:
//!
//! ```text
//!   [0..4]    magic      RESULT_MAGIC "SIR1"
//!   [4..8]    job_id     u32
//!   [8]       outcome    u8, `outcome::*`
//!   [9]       kind       u8, 0 unknown, 1 JPEG, 2 PNG
//!   [10]      orientation u8, the source's EXIF orientation (1 when absent)
//!   [11]      flags      u8, `result_flag::*`
//!   [12..16]  src_w, src_h      u16 each
//!   [16..20]  dst_w, dst_h      u16 each: the surface, as shown
//!   [20..22]  decoded    u16, lines the decoder produced
//!   [22..24]  0
//!   [24..28]  detail     i32, the store's answer for `outcome::SOURCE`; 0
//! ```
//!
//! # Regions
//!
//! A picture is one `VideoRaster` damage frame on a surface of its own size
//! (`dst_w × dst_h`, as shown): every output line is a region of one line,
//! a row `(0, y, dst_w, 1)` or a column `(x, 0, 1, dst_h)`, `FLAG_DAMAGE` on
//! each and `FLAG_LAST` on the frame's last. A consumer with frame memory
//! therefore swaps the whole picture at once; one without paints lines as
//! they come. A frame once begun is always closed: when decoding fails after
//! the first line, the lines not decoded follow in the background colour,
//! the last carrying `FLAG_LAST`, and the result says what went wrong. A job
//! that fails before its first line sends no region.
//!
//! RGB565 is the decoder's error-diffused `rgb565_ed`, little-endian as the
//! contract has it; `rgba8` is the decoder's RGB888 with alpha 255.
//!
//! # Shape
//!
//! [`Job::start`] takes a parsed job; [`Job::step`] runs it for a bounded
//! number of decoder events against a [`Source`] and a [`Sink`] and the
//! caller's lent [`Bufs`], and answers [`Progress`]. The source reads at
//! absolute offsets of the object, so a progressive JPEG's seeks are reads
//! elsewhere; it may answer [`Read::Retry`], and the job asks again later.
//! The sink may take part of what is offered; the rest is offered again.

use crate::jpeg_strip::{self, JpegStrip};
#[cfg(not(feature = "jpeg_only"))]
use crate::png_strip::{self, PngStrip};
use crate::strip_out::{Fit, OutFormat};

/// The first four bytes of a job record.
pub const JOB_MAGIC: [u8; 4] = *b"SIJ1";
/// The first four bytes of a result record.
pub const RESULT_MAGIC: [u8; 4] = *b"SIR1";
/// Bytes of a job record before its key.
pub const JOB_FIXED: usize = 38;
/// The longest key a job may name.
pub const MAX_KEY: usize = 200;
/// The longest job record.
pub const JOB_MAX: usize = JOB_FIXED + MAX_KEY;
/// Bytes of a result record.
pub const RESULT_LEN: usize = 28;

/// RFC 0010 B.2 `producer`: the Spectra strip decoder.
pub const PRODUCER: u8 = 1;
/// RFC 0010 B.2 `producer_version`: bumped when the output for the same
/// input and recipe changes.
pub const PRODUCER_VERSION: u16 = 1;

/// The `VideoRaster` record header (fluxor `contracts::video_raster`),
/// restated so the core stays free of the ABI crate; the module asserts the
/// two agree. The magic is not restated: the module passes the contract's in
/// [`Settings::raster_magic`].
pub mod raster {
    pub const HEADER: usize = 20;
    pub const FORMAT_RGB565: u8 = 0;
    pub const FORMAT_RGBA8: u8 = 1;
    pub const FLAG_LAST: u8 = 0x01;
    pub const FLAG_DAMAGE: u8 = 0x02;
}

/// A result's `outcome`.
pub mod outcome {
    /// The picture was decoded whole.
    pub const OK: u8 = 0;
    /// Neither JPEG nor PNG.
    pub const NOT_IMAGE: u8 = 1;
    /// The bytes ended before the picture did.
    pub const TRUNCATED: u8 = 2;
    /// The bytes break their format's syntax.
    pub const CORRUPT: u8 = 3;
    /// A valid picture, or a valid recipe, outside this builder's scope.
    pub const UNSUPPORTED: u8 = 4;
    /// Larger than the instance's `max_pixels`, or a table or MCU larger
    /// than the decoder's window.
    pub const TOO_LARGE: u8 = 5;
    /// The instance's buffers cannot hold this picture at this extent.
    pub const NO_MEMORY: u8 = 6;
    /// The recipe's bytes are not a B.2 recipe.
    pub const BAD_RECIPE: u8 = 7;
    /// The recipe names another builder, or another version of this one.
    pub const WRONG_PRODUCER: u8 = 8;
    /// The store refused: `detail` holds its answer.
    pub const SOURCE: u8 = 9;
    /// The job record is malformed.
    pub const BAD_JOB: u8 = 10;
}

/// A result's `flags`.
pub mod result_flag {
    /// The picture arrived as columns (EXIF orientation 5–8 applied).
    pub const TRANSPOSED: u8 = 0x01;
    /// A progressive JPEG or an Adam7 PNG, decoded at 1/8.
    pub const REDUCED: u8 = 0x02;
    /// Lines after the last decoded one were filled with the background.
    pub const FILLED: u8 = 0x04;
}

/// RFC 0010 B.2, the fields this builder reads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Recipe {
    pub profile: u8,
    pub format: u8,
    pub orientation: u8,
    pub fit: u8,
    pub width: u16,
    pub height: u16,
    pub sheet_page: u16,
    pub sheet_grid: u8,
    pub producer: u8,
    pub producer_version: u16,
    pub reserved: u16,
}

/// What a recipe asks the decoders for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Plan {
    pub target_w: u16,
    pub target_h: u16,
    pub fit: Fit,
    pub format: OutFormat,
    /// The `VideoRaster` format byte of the regions.
    pub raster_format: u8,
    pub apply_orientation: bool,
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

impl Recipe {
    pub fn parse(b: &[u8; 16]) -> Self {
        Self {
            profile: b[0],
            format: b[1],
            orientation: b[2],
            fit: b[3],
            width: le16(b, 4),
            height: le16(b, 6),
            sheet_page: le16(b, 8),
            sheet_grid: b[10],
            producer: b[11],
            producer_version: le16(b, 12),
            reserved: le16(b, 14),
        }
    }

    pub fn encode(&self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0] = self.profile;
        b[1] = self.format;
        b[2] = self.orientation;
        b[3] = self.fit;
        b[4..6].copy_from_slice(&self.width.to_le_bytes());
        b[6..8].copy_from_slice(&self.height.to_le_bytes());
        b[8..10].copy_from_slice(&self.sheet_page.to_le_bytes());
        b[10] = self.sheet_grid;
        b[11] = self.producer;
        b[12..14].copy_from_slice(&self.producer_version.to_le_bytes());
        b[14..16].copy_from_slice(&self.reserved.to_le_bytes());
        b
    }

    /// What this builder makes of the recipe, or the outcome that refuses
    /// it. A malformed field is `BAD_RECIPE`; a well-formed one this builder
    /// does not make is `UNSUPPORTED`.
    pub fn plan(&self) -> Result<Plan, u8> {
        if self.producer != PRODUCER || self.producer_version != PRODUCER_VERSION {
            return Err(outcome::WRONG_PRODUCER);
        }
        let sheet = self.profile == 4;
        if !matches!(self.profile, 1..=4)
            || self.orientation > 1
            || self.fit > 2
            || !(1..=4096).contains(&self.width)
            || !(1..=4096).contains(&self.height)
            || self.reserved != 0
            || (!sheet && (self.sheet_page != 0 || self.sheet_grid != 0))
        {
            return Err(outcome::BAD_RECIPE);
        }
        let (format, raster_format) = match self.format {
            1 => (OutFormat::Rgb565Ed, raster::FORMAT_RGB565),
            3 => (OutFormat::Rgb888, raster::FORMAT_RGBA8),
            // Ordered dither, and encoded derivatives: well-formed, not made
            // here.
            2 | 0x80..=0xFF => return Err(outcome::UNSUPPORTED),
            _ => return Err(outcome::BAD_RECIPE),
        };
        // A sheet is many pictures on one surface: a job of jobs, not this.
        if sheet {
            return Err(outcome::UNSUPPORTED);
        }
        Ok(Plan {
            target_w: self.width,
            target_h: self.height,
            // Fit 2 crops by the source's focus point when it carries one;
            // no decoder reads one yet, so it is a centre fill.
            fit: if self.fit == 1 { Fit::Fit } else { Fit::Fill },
            format,
            raster_format,
            apply_orientation: self.orientation == 0,
        })
    }
}

/// A parsed job record, borrowing its key.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct JobRecord<'a> {
    pub job_id: u32,
    pub recipe: [u8; 16],
    pub offset: u64,
    pub length: u32,
    pub key: &'a [u8],
}

/// What the front of a byte stream holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Parsed<'a> {
    /// A whole record, and its length.
    Job(JobRecord<'a>, usize),
    /// At least this many bytes are needed before it can be told.
    Need(usize),
    /// Not a record: the magic is wrong, or `key_len` is 0 or past
    /// [`MAX_KEY`]. The caller drops a byte and looks again.
    Bad,
}

impl<'a> JobRecord<'a> {
    /// Parse the record at the front of `b`.
    pub fn parse(b: &'a [u8]) -> Parsed<'a> {
        let have = core::cmp::min(b.len(), 4);
        if b[..have] != JOB_MAGIC[..have] {
            return Parsed::Bad;
        }
        if b.len() < JOB_FIXED {
            return Parsed::Need(JOB_FIXED);
        }
        let key_len = le16(b, 36) as usize;
        if key_len == 0 || key_len > MAX_KEY {
            return Parsed::Bad;
        }
        let len = JOB_FIXED + key_len;
        if b.len() < len {
            return Parsed::Need(len);
        }
        let mut recipe = [0u8; 16];
        recipe.copy_from_slice(&b[8..24]);
        let offset = le32(b, 24) as u64 | (le32(b, 28) as u64) << 32;
        Parsed::Job(
            JobRecord {
                job_id: le32(b, 4),
                recipe,
                offset,
                length: le32(b, 32),
                key: &b[JOB_FIXED..len],
            },
            len,
        )
    }

    /// Write the record into `out`; its length, or `None` when `out` is
    /// short or the key's length is out of range.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let len = JOB_FIXED + self.key.len();
        if self.key.is_empty() || self.key.len() > MAX_KEY || out.len() < len {
            return None;
        }
        out[0..4].copy_from_slice(&JOB_MAGIC);
        out[4..8].copy_from_slice(&self.job_id.to_le_bytes());
        out[8..24].copy_from_slice(&self.recipe);
        out[24..32].copy_from_slice(&self.offset.to_le_bytes());
        out[32..36].copy_from_slice(&self.length.to_le_bytes());
        out[36..38].copy_from_slice(&(self.key.len() as u16).to_le_bytes());
        out[38..len].copy_from_slice(self.key);
        Some(len)
    }
}

/// A job's result.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct JobResult {
    pub job_id: u32,
    pub outcome: u8,
    pub kind: u8,
    pub orientation: u8,
    pub flags: u8,
    pub src_w: u16,
    pub src_h: u16,
    pub dst_w: u16,
    pub dst_h: u16,
    pub decoded: u16,
    pub detail: i32,
}

impl JobResult {
    pub const fn refused(job_id: u32, outcome: u8) -> Self {
        Self {
            job_id,
            outcome,
            kind: 0,
            orientation: 1,
            flags: 0,
            src_w: 0,
            src_h: 0,
            dst_w: 0,
            dst_h: 0,
            decoded: 0,
            detail: 0,
        }
    }

    pub fn encode(&self) -> [u8; RESULT_LEN] {
        let mut b = [0u8; RESULT_LEN];
        b[0..4].copy_from_slice(&RESULT_MAGIC);
        b[4..8].copy_from_slice(&self.job_id.to_le_bytes());
        b[8] = self.outcome;
        b[9] = self.kind;
        b[10] = self.orientation;
        b[11] = self.flags;
        b[12..14].copy_from_slice(&self.src_w.to_le_bytes());
        b[14..16].copy_from_slice(&self.src_h.to_le_bytes());
        b[16..18].copy_from_slice(&self.dst_w.to_le_bytes());
        b[18..20].copy_from_slice(&self.dst_h.to_le_bytes());
        b[20..22].copy_from_slice(&self.decoded.to_le_bytes());
        b[24..28].copy_from_slice(&self.detail.to_le_bytes());
        b
    }

    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < RESULT_LEN || b[0..4] != RESULT_MAGIC {
            return None;
        }
        Some(Self {
            job_id: le32(b, 4),
            outcome: b[8],
            kind: b[9],
            orientation: b[10],
            flags: b[11],
            src_w: le16(b, 12),
            src_h: le16(b, 14),
            dst_w: le16(b, 16),
            dst_h: le16(b, 18),
            decoded: le16(b, 20),
            detail: le32(b, 24) as i32,
        })
    }
}

/// What a source read answered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Read {
    /// Bytes read into the front of the buffer; 0 at or past the end.
    Bytes(usize),
    /// Not yet: ask again, the same read, on a later step.
    Retry,
    /// The store's refusal.
    Fail(i32),
}

/// The picture's object.
pub trait Source {
    /// Read from absolute `offset` of the object into `buf`.
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Read;
}

/// Where regions go.
pub trait Sink {
    /// Take a prefix of `bytes`; how many were taken (0 when full).
    fn write(&mut self, bytes: &[u8]) -> usize;
}

/// What a step did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Progress {
    /// Work remains; step again.
    Working,
    /// Waiting on the sink to drain or the source to answer; step again
    /// later.
    Blocked,
    /// The job is over and every region is out.
    Done(JobResult),
}

/// The memory a job decodes in, lent on every step, sized by the
/// instance (see [`Bufs::bytes_for`] and its siblings). Contents are the
/// job's between steps.
pub struct Bufs<'a> {
    /// Source bytes read ahead of the decoder.
    pub input: &'a mut [u8],
    /// The decoders' byte buffers and the row buffer.
    pub bytes: &'a mut [u8],
    /// The decoders' accumulators.
    pub words: &'a mut [u32],
    /// Error diffusion and progressive DC.
    pub halves: &'a mut [i16],
    /// One region: the header and a line at four bytes a pixel.
    pub region: &'a mut [u8],
}

impl Bufs<'_> {
    /// `bytes` for lines of up to `line` pixels, PNGs up to `src_w` pixels
    /// wide, and a JPEG strip of `strip` bytes.
    ///
    /// The strip holds lines of an MCU row: [`Bufs::strip_full`] decodes
    /// every MCU row once; less, down to [`Bufs::strip_least`], decodes a
    /// picture whose MCU row does not fit once per band of lines it holds
    /// (`jpeg_strip`'s Strip). Pictures with shorter lines get more.
    pub const fn bytes_for(line: usize, src_w: usize, strip: usize) -> usize {
        let row = line * 3;
        let jpeg = strip + row;
        if !PNG {
            let _ = src_w;
            return jpeg;
        }
        // Two scanlines of the widest PNG pixel (RGBA, 16 bits) and the
        // inflate history.
        let png = PNG_WINDOW + 2 * (src_w * 8 + 1) + line * 3 + row;
        if jpeg > png {
            jpeg
        } else {
            png
        }
    }
    /// The JPEG strip that never decodes an MCU row twice, for lines of up
    /// to `line` pixels: 16 lines.
    pub const fn strip_full(line: usize) -> usize {
        crate::strip_out::MAX_STRIP_ROWS * line * 3
    }
    /// The least JPEG strip that takes every JPEG with lines of up to
    /// `line` pixels: two lines, a progressive frame's MCU row at 1/8.
    pub const fn strip_least(line: usize) -> usize {
        2 * line * 3
    }
    /// `words` for lines of up to `line` pixels.
    pub const fn words_for(line: usize) -> usize {
        line * 3
    }
    /// `halves` for lines of up to `line` pixels and progressive JPEGs up to
    /// `src_w` pixels wide.
    pub const fn halves_for(line: usize, src_w: usize) -> usize {
        // One MCU row of DC: at most 3 · h_max · v_max blocks an MCU of
        // 8 · h_max columns, sampling factors 1 or 2.
        line * 3 + 6 * (src_w.div_ceil(8) + 2)
    }
    /// `region` for lines of up to `line` pixels.
    pub const fn region_for(line: usize) -> usize {
        raster::HEADER + line * 4
    }
}

/// Whether this build decodes PNG. A build with the feature `jpeg_only`
/// carries neither `png_strip` nor `inflate`, nor their state and buffers;
/// a PNG it is given ends `UNSUPPORTED` (kind PNG) before any region.
pub const PNG: bool = cfg!(not(feature = "jpeg_only"));

/// The inflate history a PNG needs in `bytes`.
#[cfg(not(feature = "jpeg_only"))]
const PNG_WINDOW: usize = png_strip::WINDOW_LEN;
#[cfg(feature = "jpeg_only")]
const PNG_WINDOW: usize = 0;

/// The decoder a job runs.
#[allow(
    clippy::large_enum_variant,
    reason = "lives once, in the job; there is no allocator to box into"
)]
enum Dec {
    /// Before the first bytes are seen.
    Sniff,
    Jpeg(JpegStrip),
    #[cfg(not(feature = "jpeg_only"))]
    Png(PngStrip),
}

/// The geometry the decoder chose, in the form both decoders share.
#[derive(Clone, Copy)]
struct Geo {
    dst_w: u16,
    dst_h: u16,
    transposed: bool,
}

impl Geo {
    const fn line_len(&self) -> usize {
        if self.transposed {
            self.dst_h as usize
        } else {
            self.dst_w as usize
        }
    }
    const fn lines(&self) -> usize {
        if self.transposed {
            self.dst_w as usize
        } else {
            self.dst_h as usize
        }
    }
}

/// Instance settings that are not in the recipe.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Settings {
    /// The largest source `W·H` accepted.
    pub max_pixels: u32,
    /// Decoder units (MCUs, PNG scanlines) between pauses; 0 for no bound.
    pub units_per_pause: u16,
    /// The colour behind PNG transparency and of lines a failed picture
    /// never decoded.
    pub background: [u8; 3],
    /// The first four bytes of every region: the raster contract's magic.
    pub raster_magic: [u8; 4],
}

/// The plan of a refused recipe: never decoded.
const NO_PLAN: Plan = Plan {
    target_w: 1,
    target_h: 1,
    fit: Fit::Fill,
    format: OutFormat::Rgb888,
    raster_format: raster::FORMAT_RGBA8,
    apply_orientation: true,
};

/// The decoders, blank, to assign in place (see [`Job::IDLE`]).
const BLANK_JPEG: Dec = Dec::Jpeg(JpegStrip::BLANK);
#[cfg(not(feature = "jpeg_only"))]
const BLANK_PNG: Dec = Dec::Png(PngStrip::BLANK);

/// One picture in progress.
pub struct Job {
    settings: Settings,
    plan: Plan,
    result: JobResult,
    dec: Dec,
    /// The picture's bytes: the object's `base..base + limit` (no limit
    /// when `limit` is `u64::MAX`).
    base: u64,
    limit: u64,
    /// Position in the picture of the byte after `input[..in_len]`.
    pos: u64,
    in_off: usize,
    in_len: usize,
    eof: bool,
    geo: Option<Geo>,
    /// Lines decoded, and the least and greatest index among them.
    decoded: usize,
    lo: usize,
    hi: usize,
    /// Bytes of `region` still to go to the sink.
    out_off: usize,
    out_len: usize,
    /// The decoder is through: `Some(outcome)`.
    over: Option<u8>,
    /// While closing a failed frame: the next line index to fill.
    fill: Option<usize>,
    /// A region carrying `FLAG_LAST` has been queued.
    closed: bool,
}

impl Job {
    /// No job: the value a job slot starts as, to [`restart`](Self::restart)
    /// in place. A `const`, so assigning it copies it where it goes; a job
    /// built by value is staged on the stack first, and it is ~14 KiB.
    pub const IDLE: Job = Job {
        settings: Settings {
            max_pixels: 0,
            units_per_pause: 0,
            background: [0; 3],
            raster_magic: [0; 4],
        },
        plan: NO_PLAN,
        result: JobResult::refused(0, outcome::BAD_JOB),
        dec: Dec::Sniff,
        base: 0,
        limit: 0,
        pos: 0,
        in_off: 0,
        in_len: 0,
        eof: false,
        geo: None,
        decoded: 0,
        lo: usize::MAX,
        hi: 0,
        out_off: 0,
        out_len: 0,
        over: Some(outcome::BAD_JOB),
        fill: None,
        closed: false,
    };

    /// A job for `rec`, built by value (see [`IDLE`](Self::IDLE)).
    pub fn start(rec: &JobRecord, settings: Settings) -> Self {
        let mut j = Self::IDLE;
        j.restart(rec, settings);
        j
    }

    /// Make this slot the job for `rec`, in place. A recipe this builder
    /// refuses is a job that is already over.
    pub fn restart(&mut self, rec: &JobRecord, settings: Settings) {
        let planned = Recipe::parse(&rec.recipe).plan();
        self.settings = settings;
        self.plan = planned.unwrap_or(NO_PLAN);
        self.result = JobResult::refused(rec.job_id, outcome::OK);
        self.dec = Dec::Sniff;
        self.base = rec.offset;
        self.limit = if rec.length == 0 {
            u64::MAX
        } else {
            rec.length as u64
        };
        self.pos = 0;
        self.in_off = 0;
        self.in_len = 0;
        self.eof = false;
        self.geo = None;
        self.decoded = 0;
        self.lo = usize::MAX;
        self.hi = 0;
        self.out_off = 0;
        self.out_len = 0;
        self.over = planned.err();
        self.fill = None;
        self.closed = false;
    }

    /// The plan the recipe made; meaningful when the job was not refused.
    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Run for at most `budget` decoder events.
    pub fn step(
        &mut self,
        src: &mut impl Source,
        sink: &mut impl Sink,
        b: &mut Bufs,
        budget: u32,
    ) -> Progress {
        let mut n = 0;
        loop {
            // Regions first: nothing moves while one is owed.
            if self.out_off < self.out_len {
                let k = sink.write(&b.region[self.out_off..self.out_len]);
                self.out_off += k;
                if self.out_off < self.out_len {
                    return Progress::Blocked;
                }
            }
            if let Some(o) = self.over {
                if self.close_frame(b) {
                    continue;
                }
                let mut r = self.result;
                r.outcome = o;
                r.decoded = self.decoded as u16;
                if self.fill.is_some() {
                    r.flags |= result_flag::FILLED;
                }
                return Progress::Done(r);
            }
            if n >= budget {
                return Progress::Working;
            }
            n += 1;
            // Input: refill once the decoder has taken all it was offered;
            // before the format is known, gather enough bytes to tell it.
            if self.in_off == self.in_len {
                self.in_off = 0;
                self.in_len = 0;
            }
            let gather = matches!(self.dec, Dec::Sniff) && self.in_len < SNIFF;
            if (self.in_len == 0 || gather) && !self.eof {
                let free = (b.input.len() - self.in_len) as u64;
                let room = core::cmp::min(free, self.limit - self.pos) as usize;
                if room == 0 {
                    self.eof = true;
                } else {
                    let at = self.base.saturating_add(self.pos);
                    let buf = &mut b.input[self.in_len..self.in_len + room];
                    match src.read(at, buf) {
                        Read::Bytes(0) => self.eof = true,
                        Read::Bytes(k) => {
                            let k = core::cmp::min(k, room);
                            self.in_len += k;
                            self.pos += k as u64;
                        }
                        Read::Retry => return Progress::Blocked,
                        Read::Fail(code) => {
                            self.result.detail = code;
                            self.over = Some(outcome::SOURCE);
                            continue;
                        }
                    }
                }
                if gather && self.in_len < SNIFF && !self.eof {
                    continue;
                }
            }
            if matches!(self.dec, Dec::Sniff) {
                self.sniff(b);
                continue;
            }
            if self.decode_one(b) {
                return Progress::Working;
            }
        }
    }

    /// Choose the decoder from the first bytes.
    fn sniff(&mut self, b: &Bufs) {
        let head = &b.input[self.in_off..self.in_len];
        let (p, s) = (self.plan, self.settings);
        if head.len() >= 2 && head[..2] == [0xFF, 0xD8] {
            self.result.kind = 1;
            let mut jp = jpeg_strip::Params::new(p.target_w, p.target_h, p.fit, p.format);
            jp.mcus_per_call = s.units_per_pause;
            jp.max_pixels = s.max_pixels;
            jp.apply_orientation = p.apply_orientation;
            self.dec = BLANK_JPEG;
            if let Dec::Jpeg(d) = &mut self.dec {
                d.configure(jp);
            }
        } else if head.len() >= 2 && head[..2] == [0x89, b'P'] {
            self.result.kind = 2;
            self.sniff_png();
        } else {
            self.over = Some(outcome::NOT_IMAGE);
        }
    }

    /// Start the PNG decoder.
    #[cfg(not(feature = "jpeg_only"))]
    fn sniff_png(&mut self) {
        let (p, s) = (self.plan, self.settings);
        let mut pp = png_strip::Params::new(p.target_w, p.target_h, p.fit, p.format);
        pp.lines_per_call = s.units_per_pause;
        pp.max_pixels = s.max_pixels;
        pp.apply_orientation = p.apply_orientation;
        pp.background = s.background;
        self.dec = BLANK_PNG;
        if let Dec::Png(d) = &mut self.dec {
            d.configure(pp);
        }
    }

    /// A PNG, in a build without its decoder: refused before any region.
    #[cfg(feature = "jpeg_only")]
    fn sniff_png(&mut self) {
        self.over = Some(outcome::UNSUPPORTED);
    }

    /// One decoder call and what follows from its event; true when the
    /// decoder paused and the step should yield.
    fn decode_one(&mut self, b: &mut Bufs) -> bool {
        let at_end = self.in_off == self.in_len;
        let input = &b.input[self.in_off..self.in_len];
        let row_len;
        let (taken, ev) = match &mut self.dec {
            Dec::Sniff => return false,
            Dec::Jpeg(d) => {
                let need = d.info().map_or(JpegNeed::ZERO, |i| JpegNeed::of(&i));
                if !need.fits(b) {
                    self.over = Some(outcome::NO_MEMORY);
                    return false;
                }
                row_len = need.row;
                // `fits` holds, so the splits succeed; checked, because
                // `split_at_mut` carries a panic message (see
                // `strip_out::move_down`).
                let (Some((row, rest)), Some((err, rest16))) = (
                    b.bytes.split_at_mut_checked(need.row),
                    b.halves.split_at_mut_checked(need.err),
                ) else {
                    self.over = Some(outcome::NO_MEMORY);
                    return false;
                };
                // The whole MCU row when it fits; less is decoded in bands.
                let strip = need.strip.min(rest.len());
                let mut w = jpeg_strip::Work {
                    strip: &mut rest[..strip],
                    vacc: &mut b.words[..need.vacc],
                    err,
                    dc: &mut rest16[..need.dc],
                };
                let (k, e) = if at_end && self.eof {
                    (0, d.finish(&mut w, row))
                } else {
                    d.feed(input, &mut w, row)
                };
                (k, Ev::of_jpeg(e))
            }
            #[cfg(not(feature = "jpeg_only"))]
            Dec::Png(d) => {
                let need = d.info().map_or(PngNeed::ZERO, |i| PngNeed::of(&i));
                if !need.fits(b) {
                    self.over = Some(outcome::NO_MEMORY);
                    return false;
                }
                row_len = need.row;
                let Some((row, rest)) = b.bytes.split_at_mut_checked(need.row) else {
                    self.over = Some(outcome::NO_MEMORY);
                    return false;
                };
                let Some((window, rest)) = rest.split_at_mut_checked(png_strip::WINDOW_LEN) else {
                    self.over = Some(outcome::NO_MEMORY);
                    return false;
                };
                let Some((lines, rest)) = rest.split_at_mut_checked(need.lines) else {
                    self.over = Some(outcome::NO_MEMORY);
                    return false;
                };
                let mut w = png_strip::Work {
                    window,
                    lines,
                    strip: &mut rest[..need.strip],
                    vacc: &mut b.words[..need.vacc],
                    err: &mut b.halves[..need.err],
                };
                let (k, e) = if at_end && self.eof {
                    (0, d.finish(&mut w, row))
                } else {
                    d.feed(input, &mut w, row)
                };
                (k, Ev::of_png(e))
            }
        };
        self.in_off += taken;
        match ev {
            Ev::Need => {}
            Ev::Header(h) => self.header(h, b),
            Ev::Seek(offset) => {
                self.pos = offset as u64;
                self.in_off = 0;
                self.in_len = 0;
                self.eof = false;
            }
            Ev::Line { index, column } => self.line(index as usize, column, row_len, b),
            Ev::Pause => return true,
            Ev::End => self.over = Some(outcome::OK),
            Ev::Fail(o) => self.over = Some(o),
        }
        false
    }

    fn header(&mut self, h: Head, b: &Bufs) {
        let geo = Geo {
            dst_w: h.dst_w,
            dst_h: h.dst_h,
            transposed: h.transposed,
        };
        let r = &mut self.result;
        r.src_w = h.src_w;
        r.src_h = h.src_h;
        r.dst_w = h.dst_w;
        r.dst_h = h.dst_h;
        r.orientation = h.orientation;
        if h.transposed {
            r.flags |= result_flag::TRANSPOSED;
        }
        if h.reduced {
            r.flags |= result_flag::REDUCED;
        }
        self.geo = Some(geo);
        // The decoder's own buffers are checked before its next call; the
        // region is this core's.
        if Bufs::region_for(geo.line_len()) > b.region.len() {
            self.over = Some(outcome::NO_MEMORY);
        }
    }

    /// Queue the region for output line `index`, from the row buffer.
    fn line(&mut self, index: usize, column: bool, row_len: usize, b: &mut Bufs) {
        let Some(g) = self.geo else {
            self.over = Some(outcome::CORRUPT);
            return;
        };
        self.decoded += 1;
        self.lo = core::cmp::min(self.lo, index);
        self.hi = core::cmp::max(self.hi, index);
        let last = self.decoded >= g.lines();
        let Some((head, px)) = b.region.split_at_mut_checked(raster::HEADER) else {
            self.over = Some(outcome::NO_MEMORY);
            return;
        };
        let n = g.line_len();
        let row = &b.bytes[..row_len];
        if self.plan.raster_format == raster::FORMAT_RGBA8 {
            for (o, i) in px[..n * 4].chunks_exact_mut(4).zip(row.chunks_exact(3)) {
                o[..3].copy_from_slice(&i[..3]);
                o[3] = 0xFF;
            }
        } else {
            px[..n * 2].copy_from_slice(&row[..n * 2]);
        }
        let len = self.region_header(head, &g, index, column, last);
        self.queue(len, last);
    }

    /// Close a frame that failed after its first line: queue the next
    /// background line, true when one was queued.
    fn close_frame(&mut self, b: &mut Bufs) -> bool {
        if self.closed || self.decoded == 0 {
            return false;
        }
        let Some(g) = self.geo else {
            return false;
        };
        let lines = g.lines();
        let skip = |i: usize, lo: usize, hi: usize| if i >= lo && i <= hi { hi + 1 } else { i };
        let i = skip(self.fill.unwrap_or(0), self.lo, self.hi);
        if i >= lines {
            self.closed = true;
            return false;
        }
        let next = skip(i + 1, self.lo, self.hi);
        let last = next >= lines;
        self.fill = Some(next);
        let Some((head, px)) = b.region.split_at_mut_checked(raster::HEADER) else {
            return false;
        };
        let n = g.line_len();
        let [r, gr, bl] = self.settings.background;
        if self.plan.raster_format == raster::FORMAT_RGBA8 {
            for o in px[..n * 4].chunks_exact_mut(4) {
                o.copy_from_slice(&[r, gr, bl, 0xFF]);
            }
        } else {
            let v = ((r as u16 >> 3) << 11 | (gr as u16 >> 2) << 5 | bl as u16 >> 3).to_le_bytes();
            for o in px[..n * 2].chunks_exact_mut(2) {
                o.copy_from_slice(&v);
            }
        }
        let len = self.region_header(head, &g, i, g.transposed, last);
        self.queue(len, last);
        true
    }

    /// Write the header of the one-line region for line `index`; the
    /// record's length.
    fn region_header(
        &self,
        h: &mut [u8],
        g: &Geo,
        index: usize,
        column: bool,
        last: bool,
    ) -> usize {
        let (x, y, w, hh) = if column {
            (index as u16, 0, 1, g.dst_h)
        } else {
            (0, index as u16, g.dst_w, 1)
        };
        let flags = raster::FLAG_DAMAGE | if last { raster::FLAG_LAST } else { 0 };
        h[0..4].copy_from_slice(&self.settings.raster_magic);
        h[4..6].copy_from_slice(&g.dst_w.to_le_bytes());
        h[6..8].copy_from_slice(&g.dst_h.to_le_bytes());
        h[8] = self.plan.raster_format;
        h[9] = flags;
        h[10..12].copy_from_slice(&x.to_le_bytes());
        h[12..14].copy_from_slice(&y.to_le_bytes());
        h[14..16].copy_from_slice(&w.to_le_bytes());
        h[16..18].copy_from_slice(&hh.to_le_bytes());
        h[18..20].copy_from_slice(&[0, 0]);
        let bpp = if self.plan.raster_format == raster::FORMAT_RGBA8 {
            4
        } else {
            2
        };
        raster::HEADER + g.line_len() * bpp
    }

    fn queue(&mut self, len: usize, last: bool) {
        self.out_off = 0;
        self.out_len = len;
        if last {
            self.closed = true;
        }
    }
}

/// Bytes gathered before the format is told: JPEG's SOI, PNG's first two.
const SNIFF: usize = 2;

/// The geometry part of a decoder's header event.
#[derive(Clone, Copy)]
struct Head {
    src_w: u16,
    src_h: u16,
    dst_w: u16,
    dst_h: u16,
    orientation: u8,
    transposed: bool,
    reduced: bool,
}

/// A decoder event, in the form both decoders share.
#[derive(Clone, Copy)]
enum Ev {
    Need,
    Header(Head),
    Seek(u32),
    Line { index: u16, column: bool },
    Pause,
    End,
    Fail(u8),
}

impl Ev {
    fn of_jpeg(e: jpeg_strip::Event) -> Self {
        use jpeg_strip::{Event as E, Status as S};
        match e {
            E::NeedInput => Ev::Need,
            E::Header(i) => Ev::Header(Head {
                src_w: i.src_w,
                src_h: i.src_h,
                dst_w: i.dst_w,
                dst_h: i.dst_h,
                orientation: i.orientation,
                transposed: i.transposed,
                reduced: i.progressive,
            }),
            E::Seek { offset } => Ev::Seek(offset),
            E::Row { y } => Ev::Line {
                index: y,
                column: false,
            },
            E::Column { x } => Ev::Line {
                index: x,
                column: true,
            },
            E::Pause => Ev::Pause,
            E::End => Ev::End,
            E::Error(s) => Ev::Fail(match s {
                S::NotJpeg => outcome::NOT_IMAGE,
                S::Truncated => outcome::TRUNCATED,
                S::Corrupt => outcome::CORRUPT,
                S::Unsupported => outcome::UNSUPPORTED,
                S::TooLarge | S::McuTooLarge => outcome::TOO_LARGE,
                S::NoRoom => outcome::NO_MEMORY,
                S::BadParams => outcome::BAD_RECIPE,
            }),
        }
    }

    #[cfg(not(feature = "jpeg_only"))]
    fn of_png(e: png_strip::Event) -> Self {
        use png_strip::{Event as E, Status as S};
        match e {
            E::NeedInput => Ev::Need,
            E::Header(i) => Ev::Header(Head {
                src_w: i.src_w,
                src_h: i.src_h,
                dst_w: i.dst_w,
                dst_h: i.dst_h,
                orientation: i.orientation,
                transposed: i.transposed,
                reduced: i.interlaced,
            }),
            E::Row { y } => Ev::Line {
                index: y,
                column: false,
            },
            E::Column { x } => Ev::Line {
                index: x,
                column: true,
            },
            E::Pause => Ev::Pause,
            E::End => Ev::End,
            E::Error(s) => Ev::Fail(match s {
                S::NotPng => outcome::NOT_IMAGE,
                S::Truncated => outcome::TRUNCATED,
                S::Corrupt => outcome::CORRUPT,
                S::Unsupported => outcome::UNSUPPORTED,
                S::TooLarge => outcome::TOO_LARGE,
                S::NoRoom => outcome::NO_MEMORY,
                S::BadParams => outcome::BAD_RECIPE,
            }),
        }
    }
}

/// What a JPEG asks of [`Bufs`] once its header is known.
#[derive(Clone, Copy)]
struct JpegNeed {
    row: usize,
    strip: usize,
    strip_min: usize,
    vacc: usize,
    err: usize,
    dc: usize,
}

impl JpegNeed {
    const ZERO: Self = Self {
        row: 0,
        strip: 0,
        strip_min: 0,
        vacc: 0,
        err: 0,
        dc: 0,
    };
    fn of(i: &jpeg_strip::Info) -> Self {
        Self {
            row: i.row_bytes(),
            strip: i.strip_len(),
            strip_min: i.strip_min(),
            vacc: i.vacc_len(),
            err: i.err_len(),
            dc: i.dc_len(),
        }
    }
    fn fits(&self, b: &Bufs) -> bool {
        self.row + self.strip_min <= b.bytes.len()
            && self.vacc <= b.words.len()
            && self.err + self.dc <= b.halves.len()
    }
}

/// What a PNG asks of [`Bufs`] once its header is known.
#[cfg(not(feature = "jpeg_only"))]
#[derive(Clone, Copy)]
struct PngNeed {
    row: usize,
    lines: usize,
    strip: usize,
    vacc: usize,
    err: usize,
}

#[cfg(not(feature = "jpeg_only"))]
impl PngNeed {
    const ZERO: Self = Self {
        row: 0,
        lines: 0,
        strip: 0,
        vacc: 0,
        err: 0,
    };
    fn of(i: &png_strip::Info) -> Self {
        Self {
            row: i.row_bytes(),
            lines: i.lines_len(),
            strip: i.strip_len(),
            vacc: i.vacc_len(),
            err: i.err_len(),
        }
    }
    fn fits(&self, b: &Bufs) -> bool {
        self.row + png_strip::WINDOW_LEN + self.lines + self.strip <= b.bytes.len()
            && self.vacc <= b.words.len()
            && self.err <= b.halves.len()
    }
}
