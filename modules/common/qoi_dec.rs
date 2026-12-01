//! QOI decoder: a pure, streaming, allocation-free core.
//!
//! Written from the `simple_formats` specification, released revision r01
//! ("spec r01", §6), clean room. The two chunk forms that spec r01 §6.3
//! redacted were first written from the prose of the QOI 1.0 specification
//! (D. Szablewski, 2022-01-05), cited as `[QOI QOI_OP_DIFF]` and
//! `[QOI QOI_OP_LUMA]`. Released spec r02 restates them (§5.3.1, §6.3), and
//! the code matches it unchanged; it also holds the r02 vectors M22–M25.
//!
//! # Shape
//!
//! The caller owns all memory. It hands [`QoiDec::feed`] input bytes in any
//! split it likes, together with one row buffer of at least
//! [`QoiDec::row_bytes`] bytes (known once [`Event::Header`] has been
//! reported). The decoder answers with how many input bytes it consumed and
//! one [`Event`]. At end of input the caller calls [`QoiDec::finish`] until it
//! answers [`Event::End`].
//!
//! Rows are released whole, top first. A row above the last is released as
//! soon as its last pixel exists; the last row only once the whole input has
//! validated, and it carries the frame's completion [spec r01 §6.5, D-43].
//! A consumer must discard a frame whose completion never arrives.
//!
//! Integer arithmetic only, all of it in 32 bits, with no division at all
//! [spec r01 §0, §7.4].

/// Bytes in the file header [spec r01 §6.2, QOI].
pub const HEADER_LEN: usize = 14;
/// The magic, `"qoif"` [spec r01 §6.2 step 2, QOI].
pub const MAGIC: [u8; 4] = *b"qoif";
/// The end marker: seven zero bytes and a one [spec r01 §6.6, QOI].
pub const END_MARKER: [u8; 8] = [0, 0, 0, 0, 0, 0, 0, 1];

/// Largest `max_width` / `max_height` [spec r01 §6.1, D-39].
pub const MAX_SIDE: u32 = 16_384;
/// Largest `max_pixels`, 2^28 [spec r01 §6.1, D-39].
pub const MAX_PIXELS: u32 = 268_435_456;
/// Default `max_pixels`, 2^24 [spec r01 §6.1, D-39].
pub const DEFAULT_MAX_PIXELS: u32 = 16_777_216;

/// Output pixel format [spec r01 §6.1, §6.4, D-42].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OutFormat {
    /// Bytes `r, g, b, a` per pixel.
    Rgba8,
    /// `LE16` of the 5/6/5 truncation, alpha dropped.
    Rgb565,
}

impl OutFormat {
    /// Bytes per output pixel [spec r01 §6.4].
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            OutFormat::Rgba8 => 4,
            OutFormat::Rgb565 => 2,
        }
    }
}

/// Treatment of bytes after the end marker [spec r01 §6.1, §6.6].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Trailing {
    /// Terminal `E_TRAILING`; the last row is never released.
    Reject,
    /// Release the last row once the marker is verified; report
    /// `E_TRAILING` once, non-terminal, and discard the rest.
    Ignore,
}

/// Decoder parameters [spec r01 §6.1, D-39].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Params {
    pub out_format: OutFormat,
    pub max_width: u32,
    pub max_height: u32,
    pub max_pixels: u32,
    pub trailing: Trailing,
}

impl Params {
    /// The defaults of spec r01 §6.1.
    pub const DEFAULT: Params = Params {
        out_format: OutFormat::Rgba8,
        max_width: MAX_SIDE,
        max_height: MAX_SIDE,
        max_pixels: DEFAULT_MAX_PIXELS,
        trailing: Trailing::Reject,
    };

    /// Domain check; a value out of its domain is `E_PARAM` [spec r01 §1.7,
    /// §6.1, §6.7].
    pub const fn validate(&self) -> Result<(), Status> {
        let w_ok = self.max_width >= 1 && self.max_width <= MAX_SIDE;
        let h_ok = self.max_height >= 1 && self.max_height <= MAX_SIDE;
        let p_ok = self.max_pixels >= 1 && self.max_pixels <= MAX_PIXELS;
        if w_ok && h_ok && p_ok {
            Ok(())
        } else {
            Err(Status::Param)
        }
    }
}

impl Default for Params {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Status codes [spec r01 §6.7].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Param,
    Truncated,
    Magic,
    Header,
    Geometry,
    Limit,
    Overrun,
    EndMarker,
    Trailing,
}

impl Status {
    /// The code's name as spec r01 §6.7 spells it, e.g. `b"E_TRUNCATED"`.
    ///
    /// One byte string sliced by integer offsets rather than a `match` of
    /// literals, which would lower to a table of absolute pointers that a
    /// position-independent module cannot hold.
    pub fn name(self) -> &'static [u8] {
        const NAMES: &[u8] =
            b"E_PARAME_TRUNCATEDE_MAGICE_HEADERE_GEOMETRYE_LIMITE_OVERRUNE_END_MARKERE_TRAILING";
        let (at, len) = match self {
            Status::Param => (0, 7),
            Status::Truncated => (7, 11),
            Status::Magic => (18, 7),
            Status::Header => (25, 8),
            Status::Geometry => (33, 10),
            Status::Limit => (43, 7),
            Status::Overrun => (50, 9),
            Status::EndMarker => (59, 12),
            Status::Trailing => (71, 10),
        };
        &NAMES[at..at + len]
    }
}

/// The validated header [spec r01 §6.2, QOI].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Info {
    pub width: u32,
    pub height: u32,
    /// 3 or 4; informative only [spec r01 §6.3, D-41].
    pub channels: u8,
    /// 0 or 1; informative only [QOI].
    pub colorspace: u8,
}

/// What one call to [`QoiDec::feed`] or [`QoiDec::finish`] reports.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// All input given was consumed and nothing else is pending.
    NeedInput,
    /// The header validated. From now on the row buffer must hold at least
    /// [`QoiDec::row_bytes`] bytes.
    Header(Info),
    /// The row buffer passed is shorter than `needed`; nothing was consumed.
    RowBuffer { needed: usize },
    /// Row `y` is complete in the row buffer's first `row_bytes` bytes. When
    /// `complete` is set it is the last row and the frame is complete
    /// [spec r01 §6.5]. The caller must take the row before the next call.
    Row { y: u32, complete: bool },
    /// A non-terminal status, reported once [spec r01 §1.6, D-7].
    Warning(Status),
    /// A terminal status: no further row is released, and later input is
    /// consumed and discarded [spec r01 §1.6, §6.5, D-7].
    Error(Status),
    /// From [`QoiDec::finish`]: nothing more will be reported.
    End,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// Collecting the 14 header bytes.
    Header,
    /// Decoding chunks while `count < N`.
    Chunks,
    /// All `N` pixels exist; collecting the 8 marker bytes.
    Marker,
    /// Marker verified, last row held (`trailing = reject`): waiting for end
    /// of input.
    Hold,
    /// Marker verified and last row released (`trailing = ignore`).
    Released,
    /// Last row released at end of input (`trailing = reject`).
    Complete,
    /// A terminal status was reported.
    Failed,
}

/// The streaming decoder. 287 bytes of state plus the caller's row buffer
/// [spec r01 §6.8, §7.1].
pub struct QoiDec {
    params: Params,
    phase: Phase,
    /// Header staging [spec r01 §6.8].
    hdr: [u8; HEADER_LEN],
    hdr_len: u8,
    info: Info,
    /// `width·height`, at most 2^28 [spec r01 §6.2 step 5, §7.4].
    n: u32,
    /// Pixels produced so far [spec r01 §6.3].
    count: u32,
    /// Column of the next pixel in the current row.
    x: u32,
    /// Current row.
    y: u32,
    /// Previous pixel `p`, `(r, g, b, a)` [spec r01 §6.3].
    p: [u8; 4],
    /// The 64-slot table of seen pixels [spec r01 §6.3, QOI].
    index: [[u8; 4]; 64],
    /// Chunk staging: the tag byte and up to four data bytes [spec r01 §6.8].
    stage: [u8; 5],
    stage_len: u8,
    /// Total length of the chunk being staged (0 when none).
    stage_need: u8,
    /// Copies of `p` still to be produced by the current run.
    run_left: u8,
    /// End-marker staging [spec r01 §6.8].
    marker: [u8; 8],
    marker_len: u8,
    /// `E_TRAILING` already reported under `trailing = ignore`.
    trailing_seen: bool,
    /// The last row's release is due (marker verified under `ignore`).
    release_due: bool,
    /// First status reported, terminal or not.
    status: Option<Status>,
}

/// Slot of `px` in the index:
/// `(3r + 5g + 7b + 11a) mod 64` [QOI index_position, spec r01 §6.3, D-38].
/// The sum is at most 6 630 [spec r01 §7.4], so `& 63` is the `mod 64`.
#[inline]
fn slot(px: [u8; 4]) -> usize {
    let sum = 3 * px[0] as u32 + 5 * px[1] as u32 + 7 * px[2] as u32 + 11 * px[3] as u32;
    (sum & 63) as usize
}

/// Length in bytes of the chunk opened by tag `t`, 8-bit tags first
/// [spec r01 §6.3, QOI "8-bit tags have precedence"].
#[inline]
fn chunk_len(t: u8) -> u8 {
    match t {
        0xFE => 4,
        0xFF => 5,
        // [spec r01 §6.3] row `t >> 6 = 2`; [QOI QOI_OP_LUMA] two bytes.
        _ if t >> 6 == 2 => 2,
        _ => 1,
    }
}

impl QoiDec {
    /// A decoder in its initial state, or `E_PARAM` [spec r01 §1.7, §6.1].
    pub const fn new(params: Params) -> Result<QoiDec, Status> {
        if let Err(e) = params.validate() {
            return Err(e);
        }
        Ok(QoiDec {
            params,
            phase: Phase::Header,
            hdr: [0; HEADER_LEN],
            hdr_len: 0,
            info: Info {
                width: 0,
                height: 0,
                channels: 0,
                colorspace: 0,
            },
            n: 0,
            count: 0,
            x: 0,
            y: 0,
            // Initial `p = (0, 0, 0, 255)` [spec r01 §6.3, QOI].
            p: [0, 0, 0, 255],
            // `index[64]` all `(0, 0, 0, 0)` [spec r01 §6.3, QOI].
            index: [[0; 4]; 64],
            stage: [0; 5],
            stage_len: 0,
            stage_need: 0,
            run_left: 0,
            marker: [0; 8],
            marker_len: 0,
            trailing_seen: false,
            release_due: false,
            status: None,
        })
    }

    /// The parameters this decoder runs with.
    pub const fn params(&self) -> Params {
        self.params
    }

    /// The header, once [`Event::Header`] has been reported.
    pub fn info(&self) -> Option<Info> {
        if self.n == 0 {
            None
        } else {
            Some(self.info)
        }
    }

    /// Bytes of one output row: `width · 4` or `width · 2`, at most 65 536
    /// [spec r01 §6.8]. 0 before the header has validated.
    pub fn row_bytes(&self) -> usize {
        (self.info.width * self.params.out_format.bytes_per_pixel()) as usize
    }

    /// The first status reported so far, terminal or not.
    pub const fn status(&self) -> Option<Status> {
        self.status
    }

    /// The frame completed: its last row was released [spec r01 §6.5].
    pub fn is_complete(&self) -> bool {
        matches!(self.phase, Phase::Released | Phase::Complete)
    }

    fn fail(&mut self, e: Status) -> Event {
        self.phase = Phase::Failed;
        if self.status.is_none() {
            self.status = Some(e);
        }
        Event::Error(e)
    }

    /// Feed input. Returns the bytes of `input` consumed and one event.
    /// Call again (with the unconsumed rest, possibly empty) until it reports
    /// [`Event::NeedInput`]. The result depends only on the bytes, never on
    /// how they were split [spec r01 §1.3, §6.2].
    pub fn feed(&mut self, input: &[u8], row: &mut [u8]) -> (usize, Event) {
        let mut used = 0usize;
        loop {
            match self.phase {
                Phase::Header => {
                    while (self.hdr_len as usize) < HEADER_LEN && used < input.len() {
                        self.hdr[self.hdr_len as usize] = input[used];
                        self.hdr_len += 1;
                        used += 1;
                    }
                    if (self.hdr_len as usize) < HEADER_LEN {
                        return (used, Event::NeedInput);
                    }
                    return (used, self.check_header());
                }
                Phase::Chunks => {
                    let needed = self.row_bytes();
                    if row.len() < needed {
                        return (used, Event::RowBuffer { needed });
                    }
                    // A run in progress continues without input; it may be
                    // split at row boundaries [spec r01 §6.8].
                    if self.run_left > 0 {
                        if let Some(ev) = self.emit_run(row) {
                            return (used, ev);
                        }
                        continue;
                    }
                    if self.count == self.n {
                        self.phase = Phase::Marker;
                        continue;
                    }
                    if used >= input.len() {
                        return (used, Event::NeedInput);
                    }
                    if self.stage_need == 0 {
                        let t = input[used];
                        used += 1;
                        self.stage[0] = t;
                        self.stage_len = 1;
                        self.stage_need = chunk_len(t);
                    }
                    while self.stage_len < self.stage_need && used < input.len() {
                        self.stage[self.stage_len as usize] = input[used];
                        self.stage_len += 1;
                        used += 1;
                    }
                    if self.stage_len < self.stage_need {
                        return (used, Event::NeedInput);
                    }
                    self.stage_need = 0;
                    if let Some(ev) = self.apply_chunk(row) {
                        return (used, ev);
                    }
                }
                Phase::Marker => {
                    while (self.marker_len as usize) < END_MARKER.len() && used < input.len() {
                        self.marker[self.marker_len as usize] = input[used];
                        self.marker_len += 1;
                        used += 1;
                    }
                    if (self.marker_len as usize) < END_MARKER.len() {
                        return (used, Event::NeedInput);
                    }
                    // Judged only on 8 whole bytes, so a short wrong marker
                    // at end of input is `E_TRUNCATED` [spec r01 §6.6].
                    if self.marker != END_MARKER {
                        return (used, self.fail(Status::EndMarker));
                    }
                    match self.params.trailing {
                        Trailing::Reject => self.phase = Phase::Hold,
                        Trailing::Ignore => {
                            self.phase = Phase::Released;
                            self.release_due = true;
                        }
                    }
                }
                Phase::Hold => {
                    if used < input.len() {
                        // [spec r01 §6.6] `trailing = reject`: terminal, the
                        // last row is never released.
                        let ev = self.fail(Status::Trailing);
                        return (used, ev);
                    }
                    return (used, Event::NeedInput);
                }
                Phase::Released => {
                    if self.release_due {
                        // [spec r01 §6.6] `trailing = ignore`: released once
                        // the marker is verified.
                        self.release_due = false;
                        return (
                            used,
                            Event::Row {
                                y: self.info.height - 1,
                                complete: true,
                            },
                        );
                    }
                    if used < input.len() {
                        let first = !self.trailing_seen;
                        self.trailing_seen = true;
                        // The rest of the input is discarded [spec r01 §6.6].
                        let all = input.len();
                        if first {
                            if self.status.is_none() {
                                self.status = Some(Status::Trailing);
                            }
                            return (all, Event::Warning(Status::Trailing));
                        }
                        return (all, Event::NeedInput);
                    }
                    return (used, Event::NeedInput);
                }
                Phase::Complete | Phase::Failed => {
                    // After a terminal status the input is consumed and
                    // discarded [spec r01 §1.6, D-7].
                    return (input.len(), Event::NeedInput);
                }
            }
        }
    }

    /// End of input. Call until it reports [`Event::End`].
    pub fn finish(&mut self, row: &mut [u8]) -> Event {
        // Any pending work that needs no input runs first.
        let (_, ev) = self.feed(&[], row);
        if ev != Event::NeedInput {
            return ev;
        }
        match self.phase {
            // [spec r01 §6.2 step 1, §6.3 D-41, §6.6]: input ended in the
            // header, in a chunk, before `N` pixels, or in the marker.
            Phase::Header | Phase::Chunks | Phase::Marker => self.fail(Status::Truncated),
            Phase::Hold => {
                // [spec r01 §6.5]: the last row is released after the end of
                // input, with nothing after the marker.
                self.phase = Phase::Complete;
                Event::Row {
                    y: self.info.height - 1,
                    complete: true,
                }
            }
            Phase::Released | Phase::Complete | Phase::Failed => Event::End,
        }
    }

    /// Header checks, in order; the first failure gives the code
    /// [spec r01 §6.2, D-40].
    fn check_header(&mut self) -> Event {
        let h = &self.hdr;
        // Step 2 [spec r01 §6.2].
        if h[0..4] != MAGIC {
            return self.fail(Status::Magic);
        }
        let width = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
        let height = u32::from_be_bytes([h[8], h[9], h[10], h[11]]);
        let channels = h[12];
        let colorspace = h[13];
        // Step 3: channels ∈ {3, 4}, colorspace ∈ {0, 1} [spec r01 §6.2, QOI].
        if !(channels == 3 || channels == 4) || colorspace > 1 {
            return self.fail(Status::Header);
        }
        // Step 4 [spec r01 §6.2, D-40].
        if width == 0 || height == 0 {
            return self.fail(Status::Geometry);
        }
        // Step 5: the side tests first, so the product is at most 2^28 and
        // fits 32 bits [spec r01 §6.2, §7.4].
        if width > self.params.max_width || height > self.params.max_height {
            return self.fail(Status::Limit);
        }
        let n = width * height;
        if n > self.params.max_pixels {
            return self.fail(Status::Limit);
        }
        self.info = Info {
            width,
            height,
            channels,
            colorspace,
        };
        self.n = n;
        self.phase = Phase::Chunks;
        Event::Header(self.info)
    }

    /// Decode the staged chunk [spec r01 §6.3].
    fn apply_chunk(&mut self, row: &mut [u8]) -> Option<Event> {
        let s = self.stage;
        let t = s[0];
        let p = self.p;
        let px = match t {
            // QOI_OP_RGB: alpha kept [spec r01 §6.3, QOI].
            0xFE => [s[1], s[2], s[3], p[3]],
            // QOI_OP_RGBA, accepted under a 3-channel header
            // [spec r01 §6.3, D-41].
            0xFF => [s[1], s[2], s[3], s[4]],
            _ => match t >> 6 {
                // QOI_OP_INDEX; an unwritten slot is (0, 0, 0, 0)
                // [spec r01 §6.3, D-41].
                0 => self.index[(t & 63) as usize],
                // [spec r02 §5.3.1, §6.3; QOI QOI_OP_DIFF]: three 2-bit
                // fields, red in bits 5..4,
                // green in 3..2, blue in 1..0, each a change of -2..1 stored
                // plus 2, added modulo 256; alpha kept.
                1 => [
                    p[0].wrapping_add((t >> 4) & 3).wrapping_sub(2),
                    p[1].wrapping_add((t >> 2) & 3).wrapping_sub(2),
                    p[2].wrapping_add(t & 3).wrapping_sub(2),
                    p[3],
                ],
                // [spec r02 §5.3.1, §6.3; QOI QOI_OP_LUMA]: the green change
                // (6 bits, stored plus
                // 32) in the tag; the second byte holds red's change less
                // green's (high nibble) and blue's change less green's (low
                // nibble), each stored plus 8. All sums modulo 256; alpha kept.
                2 => {
                    let green = (t & 63).wrapping_sub(32);
                    let red = green.wrapping_add(s[1] >> 4).wrapping_sub(8);
                    let blue = green.wrapping_add(s[1] & 15).wrapping_sub(8);
                    [
                        p[0].wrapping_add(red),
                        p[1].wrapping_add(green),
                        p[2].wrapping_add(blue),
                        p[3],
                    ]
                }
                // QOI_OP_RUN, `t < 0xFE`: `k = (t & 63) + 1` copies of `p`
                // [spec r01 §6.3].
                _ => {
                    let k = (t & 63) as u32 + 1;
                    // Overrun: no pixel of the run is produced
                    // [spec r01 §6.3, D-41]. `count + k` ≤ 2^28 + 62.
                    if self.count + k > self.n {
                        return Some(self.fail(Status::Overrun));
                    }
                    self.run_left = k as u8;
                    return self.emit_run(row);
                }
            },
        };
        self.p = px;
        self.put(row)
    }

    /// Produce copies of `p` for the run in progress, stopping at the end of
    /// a released row [spec r01 §6.8].
    fn emit_run(&mut self, row: &mut [u8]) -> Option<Event> {
        while self.run_left > 0 {
            self.run_left -= 1;
            if let Some(ev) = self.put(row) {
                return Some(ev);
            }
        }
        None
    }

    /// Append `p` to the output, store it in the index, and release the row
    /// if it is complete and not the last [spec r01 §6.3, §6.4, §6.5].
    fn put(&mut self, row: &mut [u8]) -> Option<Event> {
        let px = self.p;
        // After each produced pixel, `index[hash(p)] ← p`, run pixels included
        // [spec r01 §6.3, D-38].
        self.index[slot(px)] = px;
        match self.params.out_format {
            OutFormat::Rgba8 => {
                let o = (self.x * 4) as usize;
                row[o..o + 4].copy_from_slice(&px);
            }
            OutFormat::Rgb565 => {
                // Truncation, alpha dropped [spec r01 §6.4, D-42].
                let u =
                    ((px[0] as u16 >> 3) << 11) | ((px[1] as u16 >> 2) << 5) | (px[2] as u16 >> 3);
                let o = (self.x * 2) as usize;
                row[o..o + 2].copy_from_slice(&u.to_le_bytes());
            }
        }
        self.count += 1;
        self.x += 1;
        if self.x < self.info.width {
            return None;
        }
        // The row is complete.
        if self.y + 1 < self.info.height {
            // [spec r01 §6.5]: row `y < height − 1` is released at once.
            let y = self.y;
            self.x = 0;
            self.y += 1;
            return Some(Event::Row { y, complete: false });
        }
        // The last row stays in the buffer until the input validates
        // [spec r01 §6.5, §6.8].
        None
    }
}
