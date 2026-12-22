//! Image encoder PIC module: `VideoRaster` regions in, an image file out.
//!
//! Today it writes PNG and APNG, produced under the `png_enc` clean room
//! (`.context/clean_room/png_enc/`; specification
//! `spec/png_enc_r01_released.md`, cited below as "spec r01"). The format
//! work lives in shared cores mounted from `modules/common`:
//!
//!   * `raster_surface` places admitted regions into the retained surface;
//!   * `png_enc` turns completed frames into PNG/APNG chunks;
//!   * `zlib_enc` is the DEFLATE compressor under it.
//!
//! This file is the fluxor wrapper. It reads the raster record stream
//! (`abi::contracts::video_raster`), admits each region through the
//! contract's `Header` and `Frames`, hands completed frames to the writer,
//! and drains the writer's bytes to the `file` output. It stops reading input
//! while a frame is being encoded, because the frame is the writer's input
//! [spec r01 §5.2]. Output bytes are a pure function of the parameters and
//! the frame contents [spec r01 §1.3]: they never depend on how input
//! arrived or how steps were sliced.

#![cfg_attr(not(feature = "host-test"), no_std)]

use core::ffi::c_void;

use abi::contracts::video_raster as vr;
use abi::SyscallTable;
use fluxor_abi as abi;

use fluxor_rt::*;

// Each core is mounted `pub`: it is shared with other mounts (the harness,
// `frame_assemble`) and this module uses part of it; a staticlib keeps its
// pub items while the link's section GC drops what the module never calls.
#[path = "../../common/bmp_enc.rs"]
pub mod bmp_enc;
#[path = "../../common/gif_enc.rs"]
pub mod gif_enc;
#[path = "../../common/jpeg_enc.rs"]
pub mod jpeg_enc;
#[path = "../../common/png_enc.rs"]
pub mod png_enc;
#[path = "../../common/qoi_enc.rs"]
pub mod qoi_enc;
#[path = "../../common/raster_surface.rs"]
pub mod raster_surface;
#[path = "../../common/y4m_enc.rs"]
pub mod y4m_enc;
#[path = "../../common/zlib_enc.rs"]
pub mod zlib_enc;

mod serve;

use png_enc::{Container, Error, FilterMode, Format, Params, PngWriter, Status, Unchanged};
use raster_surface::SurfaceAssembler;
use zlib_enc::{Deflate, Level};

use bmp_enc::{BmpError, BmpFormat, BmpParams, BmpWriter};
use qoi_enc::{QoiParams, QoiWriter};
use y4m_enc::{Chroma, RangeTag, Y4mParams, Y4mWriter};

use gif_enc::{Dither, GifBufs, GifParams, GifWriter, Loop, Palette, Transparency};
use jpeg_enc::{FrameError, Huffman, JpegParams, JpegWriter, Subsampling};

/// The writers of the `simple_formats` clean room (released spec r01,
/// `.context/clean_room/simple_formats/`, cited below as "sf r01"): one
/// unit (a header, a row) at a time into the unit buffer.
#[allow(
    clippy::large_enum_variant,
    reason = "lives once, in the module's state block; there is no allocator to box into"
)]
enum Simple {
    None,
    Bmp(BmpWriter),
    Qoi(QoiWriter),
    Y4m(Y4mWriter),
    /// The `gif_enc` clean room's writer (released spec r01, cited below as
    /// "gif r01").
    Gif(GifWriter),
    /// The `jpeg_enc` clean room's writer (released spec r01, cited below as
    /// "jpeg r01").
    Jpeg(JpegWriter),
}

/// Units a simple writer produces per step, at most.
const UNITS_PER_STEP: u32 = 8;

/// Input staging: one read's worth of raster bytes.
const IN_BUF: usize = 4096;
/// Writer work per step: rows, compressor slices and chunks. A slice of
/// work, never a result [spec r01 §6.3].
const STEP_BUDGET: u32 = 16;
/// Largest surface edge any parameter may name [spec r01 §1.4].
const EDGE_MAX: u16 = 16384;

/// Error codes, as logged [spec r01 §7].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    Param,
    Format,
    Geometry,
    SurfaceChange,
    Rect,
    Payload,
    BandOrder,
    Truncated,
    HoldOverflow,
    OutputLimit,
    NoFrame,
    FormatParam,
}

impl Fault {
    const fn text(self) -> &'static [u8] {
        match self {
            Fault::Param => b"[encode_image] E_PARAM",
            Fault::Format => b"[encode_image] E_FORMAT",
            Fault::Geometry => b"[encode_image] E_GEOMETRY",
            Fault::SurfaceChange => b"[encode_image] E_SURFACE_CHANGE",
            Fault::Rect => b"[encode_image] E_RECT",
            Fault::Payload => b"[encode_image] E_PAYLOAD (malformed raster record)",
            Fault::BandOrder => b"[encode_image] E_BAND_ORDER",
            Fault::Truncated => b"[encode_image] E_TRUNCATED",
            Fault::HoldOverflow => b"[encode_image] E_HOLD_OVERFLOW",
            Fault::OutputLimit => b"[encode_image] E_OUTPUT_LIMIT",
            Fault::NoFrame => b"[encode_image] E_NO_FRAME",
            Fault::FormatParam => b"[encode_image] E_FORMAT_PARAM",
        }
    }
}

#[repr(C)]
struct EncodeImageState {
    syscalls: *const SyscallTable,
    pixels_in: i32,
    file_out: i32,

    // ── parameters [spec r01 §1.4] ──
    container: u8,
    level: u8,
    window_bits: u8,
    filter: u8,
    color_chunks: u8,
    opaque_alpha: u8,
    input_damage: u8,
    damage_subrect: u8,
    unchanged: u8,
    _pad0: [u8; 3],
    idat_size: u32,
    max_width: u16,
    max_height: u16,
    fps_num: u16,
    fps_den: u16,
    loop_count: u32,
    frame_count: u32,
    hold_bytes: u32,

    // ── heap buffers, sized from the parameters [spec r01 §6.1] ──
    z: *mut Deflate,
    frame: *mut u8,
    canvas: *mut u8,
    out: *mut u8,
    hold: *mut u8,
    rows: *mut u8,
    surface_cap: usize,
    out_len: usize,
    hold_len: usize,
    rows_len: usize,

    writer: PngWriter,
    asm: SurfaceAssembler,
    frames: vr::Frames,
    /// The first surface: later regions must match it [spec r01 §4.2].
    first: Option<(u16, u16, u8)>,

    // ── input parsing ──
    in_buf: [u8; IN_BUF],
    in_len: u16,
    in_off: u16,
    hdr: [u8; vr::HEADER],
    hdr_len: u8,
    /// A region's pixels are still owed.
    in_region: bool,
    /// The region in progress carries `LAST`: its end ends the frame.
    region_last: bool,
    /// A completed frame waits for the writer.
    frame_pending: bool,
    input_ended: bool,
    failed: bool,
    extra_frames: u32,

    // ── BMP, QOI and Y4M [sf r01 §3.1, §4.1, §5.1] ──
    bmp_format: u8,
    row_order: u8,
    chroma: u8,
    matrix: u8,
    range: u8,
    colorspace: u8,
    _pad1: [u8; 2],
    ppm: u32,
    sar_num: u32,
    sar_den: u32,
    simple: Simple,
    /// The unit buffer: `unit_off` of `unit_len` bytes written.
    unit: *mut u8,
    unit_cap: usize,
    unit_len: usize,
    unit_off: usize,
    /// A frame is being written.
    writing: bool,
    frames_done: u32,

    // ── GIF [gif r01 §3.1] ──
    palette: u8,
    dither: u8,
    transparency: u8,
    alpha_threshold: u8,
    gif_loop: u8,
    interlace: u8,
    rect_opt: u8,
    /// A broken stream contract is closing the file [gif r01 §7.10].
    gif_closing: bool,
    colours: u16,
    delay_cs: u16,
    /// The writer's buffers [gif r01 §10], sized for `max_width` ×
    /// `max_height`; `prev`, `hist`, `fs` and `cache` only when used.
    gif_index: *mut u8,
    gif_prev: *mut u8,
    gif_hist: *mut u32,
    gif_fs: *mut i16,
    gif_keys: *mut u32,
    gif_codes: *mut u16,
    gif_cache: *mut u32,
    /// Y4M `range_tag` [sf r02 §4.1].
    range_tag: u8,

    // ── JPEG [jpeg r01 §3.1] ──
    quality: u8,
    subsampling: u8,
    huffman: u8,
    jfif: u8,
    density_units: u8,
    restart_interval: u16,
    x_density: u16,
    y_density: u16,
    optimal_max_pixels: u32,
    /// The `optimal` coefficient store [jpeg r01 §13.3], `jpeg_coef_len`
    /// entries; null with `standard`.
    jpeg_coef: *mut i16,
    jpeg_coef_len: usize,

    // ── the `exchange` provider (`serve.rs`) ──
    serve: serve::Serve,
}

mod params_def {
    use super::{p_u16, p_u32, p_u8, EncodeImageState};

    fluxor_rt::define_params! {
        EncodeImageState;
        1, container, u8, 0, enum { png = 0, apng = 1, bmp = 2, qoi = 3, y4m = 4, gif = 5, jpeg = 6 }
            => |s, d, len| {
            s.container = p_u8(d, len, 0, 0);
        };
        2, level, u8, 2, enum { store = 0, fast = 1, default = 2, max = 3 } => |s, d, len| {
            s.level = p_u8(d, len, 0, 2);
        };
        3, window_bits, u8, 15, range 8..=15 => |s, d, len| {
            s.window_bits = p_u8(d, len, 0, 15);
        };
        4, filter, u8, 0, enum { auto = 0, none = 1, sub = 2, up = 3, average = 4, paeth = 5, msad = 6 }
            => |s, d, len| {
            s.filter = p_u8(d, len, 0, 0);
        };
        5, idat_size, u32, 8192 => |s, d, len| {
            s.idat_size = p_u32(d, len, 0, 8192);
        };
        6, color_chunks, u8, 0, enum { srgb = 0, none = 1 } => |s, d, len| {
            s.color_chunks = p_u8(d, len, 0, 0);
        };
        7, opaque_alpha, u8, 0, enum { keep = 0, drop = 1 } => |s, d, len| {
            s.opaque_alpha = p_u8(d, len, 0, 0);
        };
        8, input_mode, u8, 0, enum { bands = 0, damage = 1 } => |s, d, len| {
            s.input_damage = p_u8(d, len, 0, 0);
        };
        9, max_width, u16, 1920 => |s, d, len| {
            s.max_width = p_u16(d, len, 0, 1920);
        };
        10, max_height, u16, 1080 => |s, d, len| {
            s.max_height = p_u16(d, len, 0, 1080);
        };
        11, fps_num, u16, 30 => |s, d, len| {
            s.fps_num = p_u16(d, len, 0, 30);
        };
        12, fps_den, u16, 1 => |s, d, len| {
            s.fps_den = p_u16(d, len, 0, 1);
        };
        13, loop_count, u32, 0 => |s, d, len| {
            s.loop_count = p_u32(d, len, 0, 0);
        };
        14, damage_subrect, u8, 1, enum { false = 0, true = 1 } => |s, d, len| {
            s.damage_subrect = p_u8(d, len, 0, 1);
        };
        15, unchanged, u8, 0, enum { repeat = 0, extend = 1 } => |s, d, len| {
            s.unchanged = p_u8(d, len, 0, 0);
        };
        16, frame_count, u32, 0 => |s, d, len| {
            s.frame_count = p_u32(d, len, 0, 0);
        };
        17, hold_bytes, u32, 4194304 => |s, d, len| {
            s.hold_bytes = p_u32(d, len, 0, 4_194_304);
        };
        18, bmp_format, u8, 0, enum { rgb24 = 0, rgba32 = 1, rgb565 = 2 } => |s, d, len| {
            s.bmp_format = p_u8(d, len, 0, 0);
        };
        19, row_order, u8, 0, enum { bottom_up = 0, top_down = 1 } => |s, d, len| {
            s.row_order = p_u8(d, len, 0, 0);
        };
        20, ppm, u32, 2835 => |s, d, len| {
            s.ppm = p_u32(d, len, 0, 2835);
        };
        21, sar_num, u32, 1 => |s, d, len| {
            s.sar_num = p_u32(d, len, 0, 1);
        };
        22, sar_den, u32, 1 => |s, d, len| {
            s.sar_den = p_u32(d, len, 0, 1);
        };
        23, chroma, u8, 0, enum { 420jpeg = 0, 420mpeg2 = 1, 422 = 2, 444 = 3 } => |s, d, len| {
            s.chroma = p_u8(d, len, 0, 0);
        };
        24, matrix, u8, 0, enum { bt601 = 0, bt709 = 1 } => |s, d, len| {
            s.matrix = p_u8(d, len, 0, 0);
        };
        25, range, u8, 0, enum { limited = 0, full = 1 } => |s, d, len| {
            s.range = p_u8(d, len, 0, 0);
        };
        26, colorspace, u8, 0, enum { srgb = 0, linear = 1 } => |s, d, len| {
            s.colorspace = p_u8(d, len, 0, 0);
        };
        27, palette, u8, 0, enum { median_cut = 0, fixed = 1 } => |s, d, len| {
            s.palette = p_u8(d, len, 0, 0);
        };
        28, colours, u16, 256 => |s, d, len| {
            s.colours = p_u16(d, len, 0, 256);
        };
        29, dither, u8, 0, enum { none = 0, ordered = 1, fs = 2 } => |s, d, len| {
            s.dither = p_u8(d, len, 0, 0);
        };
        30, transparency, u8, 0, enum { auto = 0, off = 1, threshold = 2 } => |s, d, len| {
            s.transparency = p_u8(d, len, 0, 0);
        };
        31, alpha_threshold, u8, 128 => |s, d, len| {
            s.alpha_threshold = p_u8(d, len, 0, 128);
        };
        32, gif_loop, u8, 0, enum { auto = 0, none = 1, count = 2 } => |s, d, len| {
            s.gif_loop = p_u8(d, len, 0, 0);
        };
        33, delay_cs, u16, 10 => |s, d, len| {
            s.delay_cs = p_u16(d, len, 0, 10);
        };
        34, interlace, u8, 0, enum { false = 0, true = 1 } => |s, d, len| {
            s.interlace = p_u8(d, len, 0, 0);
        };
        35, rect_opt, u8, 1, enum { false = 0, true = 1 } => |s, d, len| {
            s.rect_opt = p_u8(d, len, 0, 1);
        };
        36, range_tag, u8, 0, enum { full_only = 0, always = 1, none = 2 } => |s, d, len| {
            s.range_tag = p_u8(d, len, 0, 0);
        };
        // [jpeg r01 §3.1]: defaults quality 75 and 4:2:0 (D-20).
        37, quality, u8, 75, range 1..=100 => |s, d, len| {
            s.quality = p_u8(d, len, 0, 75);
        };
        38, subsampling, u8, 2, enum { 444 = 0, 422 = 1, 420 = 2, grey = 3 } => |s, d, len| {
            s.subsampling = p_u8(d, len, 0, 2);
        };
        39, restart_interval, u16, 0 => |s, d, len| {
            s.restart_interval = p_u16(d, len, 0, 0);
        };
        40, huffman, u8, 0, enum { standard = 0, optimal = 1 } => |s, d, len| {
            s.huffman = p_u8(d, len, 0, 0);
        };
        41, optimal_max_pixels, u32, 2097152, range 1..=268435456 => |s, d, len| {
            s.optimal_max_pixels = p_u32(d, len, 0, 2_097_152);
        };
        42, jfif, u8, 1, enum { false = 0, true = 1 } => |s, d, len| {
            s.jfif = p_u8(d, len, 0, 1);
        };
        43, density_units, u8, 0, range 0..=2 => |s, d, len| {
            s.density_units = p_u8(d, len, 0, 0);
        };
        44, x_density, u16, 1, range 1..=65535 => |s, d, len| {
            s.x_density = p_u16(d, len, 0, 1);
        };
        45, y_density, u16, 1, range 1..=65535 => |s, d, len| {
            s.y_density = p_u16(d, len, 0, 1);
        };
    }
}

impl EncodeImageState {
    /// The writer's parameters for `container` (`png` or `apng`), or `None`
    /// for a value outside its domain.
    fn png_params(&self, container: u8) -> Option<Params> {
        let mut p = Params::defaults();
        p.container = match container {
            0 => Container::Png,
            1 => Container::Apng,
            _ => return None,
        };
        p.level = match self.level {
            0 => Level::Store,
            1 => Level::Fast,
            2 => Level::Default,
            3 => Level::Max,
            _ => return None,
        };
        p.filter = match self.filter {
            0 => FilterMode::Auto,
            1 => FilterMode::None,
            2 => FilterMode::Sub,
            3 => FilterMode::Up,
            4 => FilterMode::Average,
            5 => FilterMode::Paeth,
            6 => FilterMode::Msad,
            _ => return None,
        };
        p.unchanged = match self.unchanged {
            0 => Unchanged::Repeat,
            1 => Unchanged::Extend,
            _ => return None,
        };
        if self.color_chunks > 1
            || self.opaque_alpha > 1
            || self.input_damage > 1
            || self.damage_subrect > 1
        {
            return None;
        }
        p.window_bits = self.window_bits as u32;
        p.idat_size = self.idat_size;
        p.srgb_chunks = self.color_chunks == 0;
        p.drop_alpha = self.opaque_alpha == 1;
        p.max_width = self.max_width as u32;
        p.max_height = self.max_height as u32;
        p.fps_num = self.fps_num as u32;
        p.fps_den = self.fps_den as u32;
        p.loop_count = self.loop_count;
        p.damage_subrect = self.damage_subrect == 1;
        p.frame_count = self.frame_count;
        Some(p)
    }
}

/// Allocate `n` zeroed bytes from the module heap, or null.
unsafe fn alloc_zeroed(sys: &SyscallTable, n: usize) -> *mut u8 {
    if n == 0 || n > u32::MAX as usize {
        return core::ptr::null_mut();
    }
    let p = (sys.heap_alloc)(n as u32);
    if !p.is_null() {
        core::ptr::write_bytes(p, 0, n);
    }
    p
}

unsafe fn log(sys: &SyscallTable, level: u8, msg: &[u8]) {
    dev_log(sys, level, msg.as_ptr(), msg.len());
}

/// A terminal fault: log it once, stop output, discard input to the end
/// [spec r01 §7].
unsafe fn fail(s: &mut EncodeImageState, f: Fault) {
    if !s.failed {
        log(&*s.syscalls, 1, f.text());
    }
    s.failed = true;
}

/// Drain the writer's committed bytes to `file`.
unsafe fn drain_out(s: &mut EncodeImageState) {
    let sys = &*s.syscalls;
    let out = core::slice::from_raw_parts(s.out, s.out_len);
    let pending = s.writer.pending(out);
    if pending.is_empty() {
        return;
    }
    // A ring refuses a write it cannot hold whole (`idat_size` may exceed
    // the ring), so offer no more than it takes now; a negative answer means
    // no limit is known.
    let room = dev_channel_writable(sys, s.file_out);
    let len = if room < 0 {
        pending.len()
    } else {
        pending.len().min(room as usize)
    };
    if len == 0 {
        return;
    }
    let n = (sys.channel_write)(s.file_out, pending.as_ptr(), len);
    if n > 0 {
        s.writer.drained(n as usize);
    }
}

/// Run the writer for one step's budget.
unsafe fn run_writer(s: &mut EncodeImageState) -> Status {
    let (w, h, bpp) = match s.first {
        Some((w, h, f)) => (w as usize, h as usize, vr::bytes_per_pixel(f).unwrap_or(4)),
        None => (0, 0, 4),
    };
    let size = w * h * bpp;
    let mut b = png_enc::Bufs {
        frame: core::slice::from_raw_parts(s.frame, size),
        canvas: if s.canvas.is_null() {
            &mut []
        } else {
            core::slice::from_raw_parts_mut(s.canvas, size)
        },
        out: core::slice::from_raw_parts_mut(s.out, s.out_len),
        hold: if s.hold.is_null() {
            &mut []
        } else {
            core::slice::from_raw_parts_mut(s.hold, s.hold_len)
        },
        z: &mut *s.z,
        rows: core::slice::from_raw_parts_mut(s.rows, s.rows_len),
    };
    s.writer.step(&mut b, STEP_BUDGET)
}

/// Map a refused raster header to its error [spec r01 §7].
fn fault_of(f: vr::Fault) -> Fault {
    match f {
        vr::Fault::UnknownFormat => Fault::Format,
        vr::Fault::SurfaceTooLarge => Fault::Geometry,
        vr::Fault::SurfaceChanged => Fault::SurfaceChange,
        vr::Fault::EmptyRegion | vr::Fault::OutsideSurface => Fault::Rect,
        vr::Fault::MixedFrame | vr::Fault::BrokenTiling => Fault::BandOrder,
        vr::Fault::Truncated | vr::Fault::BadMagic | vr::Fault::BadFlags | vr::Fault::Reserved => {
            Fault::Payload
        }
    }
}

/// Admit one decoded header and begin its region. `Err` is terminal.
unsafe fn begin_region(s: &mut EncodeImageState) -> Result<(), Fault> {
    let h = vr::Header::decode(&s.hdr).map_err(fault_of)?;
    if s.input_damage == 0 && h.is_damage() {
        // `bands` takes full-width tiling regions only [spec r01 §4.2].
        return Err(Fault::BandOrder);
    }
    let admitted = s.frames.admit(&h).map_err(fault_of)?;
    let surface = (h.surface_w, h.surface_h, h.format);
    match s.first {
        None => {
            let bpp = vr::bytes_per_pixel(h.format).ok_or(Fault::Format)? as u8;
            let len = SurfaceAssembler::surface_len(h.surface_w, h.surface_h, bpp)
                .map_err(|_| Fault::Geometry)?;
            if len as usize > s.surface_cap {
                return Err(Fault::Geometry);
            }
            s.asm
                .begin_surface(h.surface_w, h.surface_h, bpp, s.surface_cap)
                .map_err(|_| Fault::Geometry)?;
            s.first = Some(surface);
        }
        // `W`, `H` and the format are fixed by the first region
        // [spec r01 §4.2, §7 `E_SURFACE_CHANGE`].
        Some(f) if f != surface => return Err(Fault::SurfaceChange),
        Some(_) => {}
    }
    s.asm
        .begin_region(h.x, h.y, h.w, h.h, admitted.frame_start)
        .map_err(|_| Fault::Rect)?;
    s.in_region = true;
    s.region_last = h.is_last();
    s.hdr_len = 0;
    Ok(())
}

/// Parse buffered input until a frame completes or the buffer is used up.
unsafe fn parse_input(s: &mut EncodeImageState) {
    let surface = core::slice::from_raw_parts_mut(s.frame, s.surface_cap);
    while (s.in_off as usize) < s.in_len as usize && !s.frame_pending && !s.failed {
        let data = &s.in_buf[s.in_off as usize..s.in_len as usize];
        if s.in_region {
            let used = s.asm.write(surface, data);
            s.in_off += used as u16;
            if s.asm.remaining() == 0 {
                s.in_region = false;
                // A region's `LAST` ends the frame once its pixels are in.
                s.frame_pending = s.region_last;
            }
            continue;
        }
        let need = vr::HEADER - s.hdr_len as usize;
        let n = need.min(data.len());
        let at = s.hdr_len as usize;
        s.hdr[at..at + n].copy_from_slice(&data[..n]);
        s.hdr_len += n as u8;
        s.in_off += n as u16;
        if s.hdr_len as usize == vr::HEADER {
            if let Err(f) = begin_region(s) {
                fail(s, f);
            }
        }
    }
    if s.in_off == s.in_len {
        s.in_off = 0;
        s.in_len = 0;
    }
}

/// Whether input sits mid-frame: a region owed bytes, a partial header, or
/// an admitted frame not yet ended.
fn mid_frame(s: &EncodeImageState) -> bool {
    s.in_region || s.hdr_len != 0 || s.frames.in_frame()
}

/// What one read of the input produced.
enum Pump {
    /// A frame completed: the writer takes it.
    Frame,
    /// The producer hung up and nothing more will come.
    Ended,
    /// Nothing to act on this step.
    Idle,
}

/// Read and parse input toward the next frame.
unsafe fn pump_input(s: &mut EncodeImageState) -> Pump {
    let sys = &*s.syscalls;
    // `None`: no read this step (the buffer still held unparsed bytes).
    let mut read = None;
    if (s.in_len as usize) < IN_BUF && s.in_off == 0 {
        let at = s.in_len as usize;
        let n = (sys.channel_read)(s.pixels_in, s.in_buf.as_mut_ptr().add(at), IN_BUF - at);
        if n > 0 {
            s.in_len += n as u16;
        }
        read = Some(n);
    }
    parse_input(s);
    if s.frame_pending {
        return Pump::Frame;
    }
    // Input has ended only when a read found nothing after the producer
    // hung up: a step that parsed a full buffer without reading must not
    // end it, or bytes still in the channel are lost.
    let empty_read = matches!(read, Some(n) if n <= 0);
    if empty_read && s.in_len == 0 && stream_status(sys, s.pixels_in) != StreamStatus::Open {
        if mid_frame(s) {
            // Animated outputs say so by code [spec r01 §7]; a still's lone
            // frame is simply not there.
            let m: &[u8] = if s.container == 1 || s.container == 4 {
                b"[encode_image] E_PARTIAL_FRAME: the unfinished frame is discarded"
            } else {
                b"[encode_image] input ended inside the frame"
            };
            log(sys, 2, m);
        }
        s.input_ended = true;
        return Pump::Ended;
    }
    Pump::Idle
}

/// Construct the BMP, QOI or Y4M path: validate its parameters and allocate
/// the surface and unit buffer. The PNG buffers are not allocated.
unsafe fn new_simple(s: &mut EncodeImageState) -> i32 {
    let sys = &*s.syscalls;
    let edges_ok = (1..=EDGE_MAX).contains(&s.max_width) && (1..=EDGE_MAX).contains(&s.max_height);
    let (mw, mh) = (s.max_width as u32, s.max_height as u32);
    let writer = match s.container {
        2 => bmp_params(s).map(|p| (Simple::Bmp(BmpWriter::new(p)), bmp_enc::unit_capacity(mw))),
        3 => qoi_params(s).map(|p| (Simple::Qoi(QoiWriter::new(p)), qoi_enc::unit_capacity(mw))),
        4 if s.chroma <= 3
            && s.matrix <= 1
            && s.range <= 1
            && s.range_tag <= 2
            && s.opaque_alpha == 0 =>
        {
            let p = Y4mParams {
                fps_num: s.fps_num as u32,
                fps_den: s.fps_den as u32,
                sar_num: s.sar_num,
                sar_den: s.sar_den,
                chroma: match s.chroma {
                    0 => Chroma::C420Jpeg,
                    1 => Chroma::C420Mpeg2,
                    2 => Chroma::C422,
                    _ => Chroma::C444,
                },
                bt709: s.matrix == 1,
                full: s.range == 1,
                range_tag: match s.range_tag {
                    0 => RangeTag::FullOnly,
                    1 => RangeTag::Always,
                    _ => RangeTag::None,
                },
            };
            p.valid()
                .then_some((Simple::Y4m(Y4mWriter::new(p)), y4m_enc::unit_capacity(mw)))
        }
        5 => gif_params(s).map(|p| (Simple::Gif(GifWriter::new(p)), gif_enc::unit_capacity(mw))),
        6 => jpeg_params(s).map(|p| (Simple::Jpeg(JpegWriter::new(p)), jpeg_enc::unit_capacity())),
        _ => None,
    };
    let Some((writer, unit_cap)) = writer.filter(|_| edges_ok) else {
        // Out of domain, or a forbidden combination: no output [sf r01 §1.7].
        log(sys, 1, Fault::Param.text());
        return -22;
    };
    s.surface_cap = mw as usize * mh as usize * 4;
    s.frame = alloc_zeroed(sys, s.surface_cap);
    s.unit = alloc_zeroed(sys, unit_cap);
    if s.frame.is_null() || s.unit.is_null() {
        log(
            sys,
            1,
            b"[encode_image] refusing to construct: heap too small for these parameters",
        );
        return -12;
    }
    let extra_ok = match &writer {
        Simple::Gif(_) => alloc_gif(s),
        Simple::Jpeg(wr) => alloc_jpeg(s, &wr.params()),
        _ => true,
    };
    if !extra_ok {
        log(
            sys,
            1,
            b"[encode_image] refusing to construct: heap too small for these parameters",
        );
        return -12;
    }
    s.unit_cap = unit_cap;
    core::ptr::write(&mut s.simple, writer);
    core::ptr::write(&mut s.asm, SurfaceAssembler::new());
    core::ptr::write(&mut s.frames, vr::Frames::new(s.max_width, s.max_height));
    core::ptr::write(&mut s.first, None);
    0
}

/// The BMP parameters [sf r01 §3.1], or `None` outside their domain or with
/// `opaque_alpha = drop` [sf r01 §1.7].
fn bmp_params(s: &EncodeImageState) -> Option<BmpParams> {
    if s.bmp_format > 2 || s.row_order > 1 || s.opaque_alpha != 0 {
        return None;
    }
    let p = BmpParams {
        format: match s.bmp_format {
            0 => BmpFormat::Rgb24,
            1 => BmpFormat::Rgba32,
            _ => BmpFormat::Rgb565,
        },
        top_down: s.row_order == 1,
        ppm: s.ppm,
    };
    p.valid().then_some(p)
}

/// The QOI parameters [sf r01 §5.1], or `None` outside their domain.
fn qoi_params(s: &EncodeImageState) -> Option<QoiParams> {
    (s.colorspace <= 1 && s.opaque_alpha <= 1).then_some(QoiParams {
        drop_alpha: s.opaque_alpha == 1,
        linear: s.colorspace == 1,
    })
}

/// The GIF parameters [gif r01 §3.1], or `None` outside their domain
/// [gif r01 §3.2].
fn gif_params(s: &EncodeImageState) -> Option<GifParams> {
    let p = GifParams {
        palette: match s.palette {
            0 => Palette::MedianCut,
            1 => Palette::Fixed,
            _ => return None,
        },
        colours: s.colours,
        dither: match s.dither {
            0 => Dither::None,
            1 => Dither::Ordered,
            2 => Dither::Fs,
            _ => return None,
        },
        transparency: match s.transparency {
            0 => Transparency::Auto,
            1 => Transparency::Off,
            2 => Transparency::Threshold(s.alpha_threshold),
            _ => return None,
        },
        looping: match s.gif_loop {
            0 => Loop::Auto,
            1 => Loop::None,
            // `loop_count` is shared with APNG; GIF stores 16 bits.
            2 if s.loop_count <= u16::MAX as u32 => Loop::Count(s.loop_count as u16),
            _ => return None,
        },
        delay_cs: s.delay_cs,
        interlace: match s.interlace {
            0 => false,
            1 => true,
            _ => return None,
        },
        rect_opt: match s.rect_opt {
            0 => false,
            1 => true,
            _ => return None,
        },
    };
    (p.valid() && s.opaque_alpha == 0).then_some(p)
}

/// The JPEG parameters [jpeg r01 §3.1], or `None` outside their domain
/// [jpeg r01 §3.2]. JPEG has no alpha [jpeg r01 §2.4], so `opaque_alpha`
/// must stay `keep`.
fn jpeg_params(s: &EncodeImageState) -> Option<JpegParams> {
    let p = JpegParams {
        quality: s.quality,
        subsampling: match s.subsampling {
            0 => Subsampling::S444,
            1 => Subsampling::S422,
            2 => Subsampling::S420,
            3 => Subsampling::Grey,
            _ => return None,
        },
        restart_interval: s.restart_interval,
        huffman: match s.huffman {
            0 => Huffman::Standard,
            1 => Huffman::Optimal,
            _ => return None,
        },
        optimal_max_pixels: s.optimal_max_pixels,
        jfif: match s.jfif {
            0 => false,
            1 => true,
            _ => return None,
        },
        density_units: s.density_units,
        x_density: s.x_density,
        y_density: s.y_density,
    };
    (p.valid() && s.opaque_alpha == 0).then_some(p)
}

/// Allocate the `optimal` coefficient store [jpeg r01 §13.3], sized for
/// `max_width` × `max_height` within `optimal_max_pixels`; false when the
/// heap cannot hold it. `standard` needs none [jpeg r01 §13.2].
unsafe fn alloc_jpeg(s: &mut EncodeImageState, p: &JpegParams) -> bool {
    let n = JpegWriter::coef_cap(p, s.max_width as u32, s.max_height as u32);
    if n == 0 {
        return true;
    }
    s.jpeg_coef = alloc_zeroed(&*s.syscalls, 2 * n) as *mut i16;
    s.jpeg_coef_len = n;
    !s.jpeg_coef.is_null() && (s.jpeg_coef as usize).is_multiple_of(2)
}

/// Allocate the GIF writer's buffers [gif r01 §10]; false when the heap
/// cannot hold them. `u32`/`u16` buffers are checked for alignment.
unsafe fn alloc_gif(s: &mut EncodeImageState) -> bool {
    let sys = &*s.syscalls;
    let (mw, mh) = (s.max_width as u32, s.max_height as u32);
    s.gif_index = alloc_zeroed(sys, GifWriter::index_len(mw, mh));
    s.gif_keys = alloc_zeroed(sys, gif_enc::DICT_SLOTS * 4) as *mut u32;
    s.gif_codes = alloc_zeroed(sys, gif_enc::DICT_SLOTS * 2) as *mut u16;
    let mut ok = !s.gif_index.is_null() && !s.gif_keys.is_null() && !s.gif_codes.is_null();
    if s.rect_opt == 1 {
        s.gif_prev = alloc_zeroed(sys, GifWriter::prev_len(mw, mh));
        ok &= !s.gif_prev.is_null();
    }
    if s.palette == 0 {
        s.gif_hist = alloc_zeroed(sys, gif_enc::HIST_BINS * 4) as *mut u32;
        s.gif_cache = alloc_zeroed(sys, gif_enc::CACHE_SLOTS * 8) as *mut u32;
        ok &= !s.gif_hist.is_null() && !s.gif_cache.is_null();
    }
    if s.dither == 2 {
        s.gif_fs = alloc_zeroed(sys, GifWriter::fs_len(mw) * 2) as *mut i16;
        ok &= !s.gif_fs.is_null();
    }
    ok && (s.gif_keys as usize).is_multiple_of(4)
        && (s.gif_codes as usize).is_multiple_of(2)
        && (s.gif_hist as usize).is_multiple_of(4)
        && (s.gif_cache as usize).is_multiple_of(4)
        && (s.gif_fs as usize).is_multiple_of(2)
}

/// A slice over a module buffer, or an empty one when it was not allocated.
unsafe fn buf<'a, T>(p: *mut T, len: usize) -> &'a mut [T] {
    if p.is_null() {
        &mut []
    } else {
        core::slice::from_raw_parts_mut(p, len)
    }
}

/// The GIF writer's buffers as slices.
unsafe fn gif_bufs<'a>(s: &EncodeImageState) -> GifBufs<'a> {
    let (mw, mh) = (s.max_width as u32, s.max_height as u32);
    GifBufs {
        index: buf(s.gif_index, GifWriter::index_len(mw, mh)),
        prev: buf(s.gif_prev, GifWriter::prev_len(mw, mh)),
        hist: buf(s.gif_hist, gif_enc::HIST_BINS),
        fs: buf(s.gif_fs, GifWriter::fs_len(mw)),
        dict_keys: buf(s.gif_keys, gif_enc::DICT_SLOTS),
        dict_codes: buf(s.gif_codes, gif_enc::DICT_SLOTS),
        cache: buf(s.gif_cache, 2 * gif_enc::CACHE_SLOTS),
    }
}

/// Write as much of the current unit as the output takes.
unsafe fn drain_unit(s: &mut EncodeImageState) {
    let sys = &*s.syscalls;
    while s.unit_off < s.unit_len {
        let room = dev_channel_writable(sys, s.file_out);
        let left = s.unit_len - s.unit_off;
        let n = if room < 0 {
            left
        } else {
            left.min(room as usize)
        };
        if n == 0 {
            return;
        }
        let w = (sys.channel_write)(s.file_out, s.unit.add(s.unit_off), n);
        if w <= 0 {
            return;
        }
        s.unit_off += w as usize;
    }
}

/// The simple writer's next unit of the current frame into the unit buffer:
/// its length, or `None` once the writer has nothing more to write.
unsafe fn next_unit(s: &mut EncodeImageState) -> Option<usize> {
    let (w, h, f) = s.first.unwrap_or((0, 0, 0));
    let bpp = vr::bytes_per_pixel(f).unwrap_or(4);
    let frame = core::slice::from_raw_parts(s.frame, w as usize * h as usize * bpp);
    let unit = core::slice::from_raw_parts_mut(s.unit, s.unit_cap);
    let mut gb = gif_bufs(s);
    let coef = buf(s.jpeg_coef, s.jpeg_coef_len);
    match &mut s.simple {
        Simple::Bmp(wr) => wr.next_unit(frame, unit),
        Simple::Qoi(wr) => wr.next_unit(frame, unit),
        Simple::Y4m(wr) => wr.next_unit(frame, unit),
        Simple::Gif(wr) => wr.next_unit(frame, &mut gb, unit),
        Simple::Jpeg(wr) => wr.next_unit(frame, coef, unit),
        Simple::None => None,
    }
}

/// Run the writer through up to `UNITS_PER_STEP` units of the current frame
/// (or, for GIF, of whatever it has to write).
unsafe fn write_units(s: &mut EncodeImageState) -> StepReturn {
    for _ in 0..UNITS_PER_STEP {
        match next_unit(s) {
            Some(n) => {
                s.unit_len = n;
                s.unit_off = 0;
                drain_unit(s);
                if s.unit_off < s.unit_len {
                    return StepReturn::Continue;
                }
            }
            None => {
                s.writing = false;
                s.frames_done += 1;
                break;
            }
        }
    }
    StepReturn::Burst
}

/// After a terminal fault: close a begun GIF, then discard what input there
/// is [spec r01 §7] and wait for more (a write wakes the module, and a read
/// that leaves bytes unread is owed a pass) or, once the producer has hung up
/// and nothing is left, finish.
unsafe fn failed_step(s: &mut EncodeImageState) -> StepReturn {
    let sys = &*s.syscalls;
    if gif_close(s) {
        // A unit `file` refused waits for it to drain; otherwise more of
        // the closing GIF is due now.
        if s.unit_off >= s.unit_len {
            dev_wake_self(sys);
        }
        return StepReturn::Continue;
    }
    let n = (sys.channel_read)(s.pixels_in, s.in_buf.as_mut_ptr(), IN_BUF);
    if n <= 0 && stream_status(sys, s.pixels_in) != StreamStatus::Open {
        return StepReturn::Done;
    }
    StepReturn::Continue
}

/// After a terminal fault, a GIF that has begun is closed at its last good
/// frame [gif r01 §7.10, D-37]. True while that is still being written.
unsafe fn gif_close(s: &mut EncodeImageState) -> bool {
    let Simple::Gif(wr) = &mut s.simple else {
        return false;
    };
    if !wr.started() {
        return false;
    }
    if !s.gif_closing {
        s.gif_closing = true;
        if wr.waiting() {
            wr.end_input();
            s.writing = true;
        }
    }
    drain_unit(s);
    if s.unit_off < s.unit_len {
        return true;
    }
    if s.writing {
        write_units(s);
        return true;
    }
    false
}

/// One step of the BMP, QOI or Y4M path. Same input rules as PNG; the writer
/// works through a completed frame unit by unit while input waits.
unsafe fn step_simple(s: &mut EncodeImageState) -> StepReturn {
    drain_unit(s);
    if s.unit_off < s.unit_len {
        return StepReturn::Continue;
    }
    if s.writing {
        return write_units(s);
    }
    // A BMP or QOI holds one image: it is complete and drained [sf r01 §3.5,
    // §5.5]. Later input is not read, as for PNG.
    if s.frames_done > 0 && !matches!(s.simple, Simple::Y4m(_) | Simple::Gif(_)) {
        return StepReturn::Done;
    }
    if s.frame_pending {
        s.frame_pending = false;
        let (w, h, f) = s.first.unwrap_or((0, 0, 0));
        let (w, h, rgba) = (w as u32, h as u32, f == vr::FORMAT_RGBA8);
        // The frame checks of [sf r01 §1.4] 1–4 were made at admission;
        // check 5 is the writer's.
        let frame_len = w as usize * h as usize * if rgba { 4 } else { 2 };
        // `Err(true)` is a geometry refusal, `Err(false)` a format one. Each
        // fault is then named by a literal: a `Fault` chosen at run time
        // makes `fail` a pointer table, which a PIC module cannot hold.
        let started: Result<(), bool> = match &mut s.simple {
            Simple::Bmp(wr) => wr.start(w, h, rgba).map_err(|BmpError::FormatParam| false),
            Simple::Qoi(wr) => {
                wr.start(w, h, rgba);
                Ok(())
            }
            Simple::Y4m(wr) => {
                wr.start(w, h, rgba);
                Ok(())
            }
            // Admission already fixed the size and format [gif r01 §7.10].
            Simple::Gif(wr) => wr.frame(w, h, rgba).map_err(|_| false),
            // [jpeg r01 §3.3]: a refused frame writes nothing. Admission
            // already held the size to `max_width` × `max_height`, which the
            // store is sized for.
            Simple::Jpeg(wr) => wr
                .start(w, h, rgba, frame_len, s.jpeg_coef_len)
                .map_err(|e| matches!(e, FrameError::TooLarge | FrameError::Dimensions)),
            Simple::None => Err(false),
        };
        match started {
            Ok(()) => {}
            Err(true) => {
                fail(s, Fault::Geometry);
                return failed_step(s);
            }
            Err(false) => {
                fail(s, Fault::FormatParam);
                return failed_step(s);
            }
        }
        s.writing = true;
        return StepReturn::Burst;
    }
    if s.input_ended {
        return StepReturn::Done;
    }
    match pump_input(s) {
        Pump::Frame => StepReturn::Burst,
        Pump::Ended => {
            if s.frames_done == 0 {
                // [sf r01 §3.5, §4.7, §5.5]: the output is empty, and so is
                // a GIF's [gif r02 §7.9, D-36 as revised].
                fail(s, Fault::NoFrame);
                return failed_step(s);
            }
            if let Simple::Gif(wr) = &mut s.simple {
                // The deferred frame 1 and the trailer [gif r01 §7.8, D-35].
                wr.end_input();
                s.writing = true;
                return StepReturn::Burst;
            }
            StepReturn::Done
        }
        Pump::Idle => StepReturn::Continue,
    }
}

fluxor_rt::module_facts! {
    state: EncodeImageState,
    // Two 1920×1080 RGBA8 surfaces, the 4 MiB default hold buffer, the
    // compressor and rows [spec r01 §6.1]: ~22 MiB at the defaults. Larger
    // parameters fail `module_new` cleanly when the heap cannot hold them.
    arena: 32 * 1024 * 1024,
}

/// # Safety
/// Kernel module-ABI entry point: `state` is the loader-owned instance block
/// of `state_size` bytes, `syscalls` the kernel's syscall table, and `params`
/// the config TLV blob of `params_len` bytes (may be null when it is empty).
#[cfg_attr(not(feature = "host-test"), no_mangle)]
#[link_section = ".text.module_new"]
pub unsafe extern "C" fn module_new(
    in_chan: i32,
    out_chan: i32,
    _ctrl_chan: i32,
    params: *const u8,
    params_len: usize,
    state: *mut u8,
    state_size: usize,
    syscalls: *const c_void,
) -> i32 {
    unsafe {
        if syscalls.is_null() {
            return -2;
        }
        if state.is_null() || state_size < core::mem::size_of::<EncodeImageState>() {
            return -5;
        }
        // Every field is written before it is read: zero the block so the
        // pointers and flags start null and false.
        core::ptr::write_bytes(state, 0, core::mem::size_of::<EncodeImageState>());
        let s = &mut *(state as *mut EncodeImageState);
        s.syscalls = syscalls as *const SyscallTable;
        let sys = &*s.syscalls;
        s.pixels_in = in_chan;
        s.file_out = out_chan;

        let is_tlv =
            !params.is_null() && params_len >= 4 && *params == 0xFE && *params.add(1) == 0x01;
        if is_tlv {
            params_def::set_defaults(s);
            params_def::parse_tlv(s, params, params_len);
        } else {
            params_def::set_defaults(s);
        }
        core::ptr::write(&mut s.simple, Simple::None);
        // The `exchange` provider: `requests` and `answers`, in place of
        // `pixels` and `file`. The two modes share the encoder and the heap,
        // so an instance is one or the other.
        s.serve.requests = dev_channel_port(sys, 0, 1);
        s.serve.answers = dev_channel_port(sys, 1, 1);
        if s.serve.requests >= 0 || s.serve.answers >= 0 {
            if s.serve.requests < 0 || s.serve.answers < 0 || in_chan >= 0 || out_chan >= 0 {
                log(
                    sys,
                    1,
                    b"[encode_image] E_PARAM: wire requests and answers together, and neither with pixels or file",
                );
                return -22;
            }
            return serve::new(s);
        }
        s.serve.requests = -1;
        if s.container >= 2 {
            return new_simple(s);
        }
        let hold_len = if s.container == 1 && s.unchanged == 1 {
            s.hold_bytes as usize
        } else {
            0
        };
        let prm = match s.png_params(s.container) {
            Some(p)
                if p.validate(hold_len).is_ok()
                    && s.max_width <= EDGE_MAX
                    && s.max_height <= EDGE_MAX =>
            {
                p
            }
            _ => {
                log(sys, 1, Fault::Param.text());
                return -22;
            }
        };

        // Buffers [spec r01 §6.1]. The format is unknown until the first
        // region, so surfaces are sized for 4 bytes a pixel.
        s.surface_cap = s.max_width as usize * s.max_height as usize * 4;
        s.out_len = png_enc::out_capacity(prm.idat_size);
        s.rows_len = png_enc::rows_capacity(prm.max_width);
        s.hold_len = hold_len;
        s.z = alloc_zeroed(sys, core::mem::size_of::<Deflate>()) as *mut Deflate;
        s.frame = alloc_zeroed(sys, s.surface_cap);
        s.out = alloc_zeroed(sys, s.out_len);
        s.rows = alloc_zeroed(sys, s.rows_len);
        if prm.container == Container::Apng {
            s.canvas = alloc_zeroed(sys, s.surface_cap);
        }
        if hold_len > 0 {
            s.hold = alloc_zeroed(sys, hold_len);
        }
        let short = s.z.is_null()
            || !(s.z as usize).is_multiple_of(core::mem::align_of::<Deflate>())
            || s.frame.is_null()
            || s.out.is_null()
            || s.rows.is_null()
            || (prm.container == Container::Apng && s.canvas.is_null())
            || (hold_len > 0 && s.hold.is_null());
        if short {
            log(
                sys,
                1,
                b"[encode_image] refusing to construct: heap too small for these parameters",
            );
            return -12;
        }
        // An all-zero `Deflate` is a valid value (integers, bools and
        // fieldless enums); `reset` then sets it up for real.
        if (*s.z).reset(prm.level, prm.window_bits).is_err() {
            log(sys, 1, Fault::Param.text());
            return -22;
        }
        core::ptr::write(&mut s.writer, PngWriter::new(prm));
        core::ptr::write(&mut s.asm, SurfaceAssembler::new());
        core::ptr::write(&mut s.frames, vr::Frames::new(s.max_width, s.max_height));
        core::ptr::write(&mut s.first, None);
        0
    }
}

#[cfg_attr(not(feature = "host-test"), no_mangle)]
#[link_section = ".text.module_step"]
pub extern "C" fn module_step(state: *mut u8) -> StepReturn {
    unsafe {
        if state.is_null() {
            return StepReturn::error(-1);
        }
        let s = &mut *(state as *mut EncodeImageState);
        if s.syscalls.is_null() {
            return StepReturn::error(-1);
        }
        let sys = &*s.syscalls;

        if s.serve.requests >= 0 {
            return serve::step(s);
        }
        if s.failed {
            return failed_step(s);
        }
        if s.container >= 2 {
            return step_simple(s);
        }

        drain_out(s);
        let status = run_writer(s);
        drain_out(s);
        match status {
            Status::Failed(e) => {
                fail(
                    s,
                    match e {
                        Error::Truncated => Fault::Truncated,
                        Error::HoldOverflow => Fault::HoldOverflow,
                        Error::OutputLimit => Fault::OutputLimit,
                        _ => Fault::Param,
                    },
                );
                return failed_step(s);
            }
            Status::Finished => {
                if s.writer
                    .pending(core::slice::from_raw_parts(s.out, s.out_len))
                    .is_empty()
                {
                    return StepReturn::Done;
                }
                return StepReturn::Continue;
            }
            Status::Working => return StepReturn::Burst,
            Status::NeedDrain => return StepReturn::Continue,
            Status::Ready => {}
        }

        // The writer is ready: hand it a completed frame, or read toward one.
        if s.frame_pending {
            s.frame_pending = false;
            let (w, h, f) = s.first.unwrap_or((0, 0, 0));
            let format = if f == vr::FORMAT_RGBA8 {
                Format::Rgba8
            } else {
                Format::Rgb565
            };
            match s.writer.frame_ready(w as u32, h as u32, format) {
                Ok(()) => return StepReturn::Burst,
                Err(Error::ExtraFrame) => {
                    // Non-terminal: the frame is discarded [spec r01 §7].
                    if s.extra_frames == 0 {
                        log(
                            sys,
                            2,
                            b"[encode_image] E_EXTRA_FRAME: input after the end is discarded",
                        );
                    }
                    s.extra_frames = s.extra_frames.saturating_add(1);
                }
                Err(_) => fail(s, Fault::Param),
            }
            if s.failed {
                return failed_step(s);
            }
        }
        if s.input_ended {
            return StepReturn::Continue;
        }
        match pump_input(s) {
            Pump::Frame => StepReturn::Burst,
            Pump::Ended => {
                // End of input [spec r01 §5.6, §7].
                s.writer.end_input();
                StepReturn::Burst
            }
            Pump::Idle => StepReturn::Continue,
        }
    }
}

// The browser runtime's entry points (`module_init_wasm` and
// `module_step_wasm`), wrapping the ABI entries above.
fluxor_rt::wasm_entry!();
