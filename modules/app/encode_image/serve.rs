//! `encode_image` as an `exchange` provider: each request is one picture, and
//! its answer is that picture as an image file (`abi::contracts::exchange`).
//!
//! ```text
//!   HEAD ──checked──▶ Collecting ──last body byte──▶ Answering ──last byte──▶ free
//!   (verb, content-     (header admitted, surface      (response HEAD OK,
//!    type, accept)       sized by it, pixels in,        then the file in BODYs
//!                        CREDIT a window at a time)     under the requester's credit)
//! ```
//!
//! A request is a CALL with verb 0 whose `content-type` is
//! `video_raster::MEDIA_TYPE` and whose body is one whole-surface
//! `VideoRaster` record (`Header::whole`). `accept` names the file:
//! `image/png`, `image/bmp`, `image/qoi` or `image/jpeg` (`*/*` and `image/*`
//! take `container`); without one the answer is `container`'s. The target is
//! not read. Refusals are raised (`flag::RAISED`) and carry no body:
//!
//! - REFUSED: another op or verb, BROADCAST, another `content-type`, an
//!   `accept` naming no file this instance writes, a BMP `rgb565` file asked
//!   of RGBA8 pixels;
//! - TOO_LARGE: a surface past `max_width` × `max_height` (seen from the
//!   header, before any pixel moves), a JPEG `optimal` frame past
//!   `optimal_max_pixels`, a surface the heap cannot hold;
//! - FAILED: a malformed or truncated record, a body longer than its header;
//! - BUSY: one exchange is being served and [`WAIT`] more are waiting.
//!
//! One exchange is served at a time: its surface is allocated at its own size
//! when its header is admitted and freed when it ends, and the encoder is made
//! anew for it, so nothing carries from one file to the next. Up to [`WAIT`]
//! further CALLs are held, their HEADs read (a channel carries every
//! exchange, so a HEAD left unread would hold back the records of the one
//! being served) but granted no request-body credit, which is how the
//! contract holds a body back; each is served in turn, oldest first.
//!
//! The answer's bytes are the bytes the stream ports write for that one frame
//! with the same parameters: the same cores run the same calls in the same
//! order; only the channel the bytes leave on differs.

use super::*;

use abi::contracts::exchange::{
    self as ex, abort, flag, op, outcome, parse_request, ExchangeId, Plain, Record, RequestHead,
    ResponseHead, BODY_MAX, HDR, RECORD_MAX,
};

/// CALLs held, unread past their HEAD, while one is served.
const WAIT: usize = 4;
/// Request-body credit granted at a time.
const WINDOW: u32 = 64 * 1024;
/// Records taken off `requests` per step.
const RECORDS_PER_STEP: usize = 8;
/// Records written to `answers` per step.
const ANSWERS_PER_STEP: usize = 4;
/// Writer calls per step: PNG steps of `STEP_BUDGET` units, or units of a
/// simple writer.
const WORK_PER_STEP: u32 = UNITS_PER_STEP;
/// A CREDIT, an ABORT or a refusal.
const CTL_MAX: usize = HDR + ex::RESP_HEAD_FIXED + 4;

// The files served, by their `container` code.
const C_PNG: u8 = 0;
const C_BMP: u8 = 2;
const C_QOI: u8 = 3;
const C_JPEG: u8 = 6;

const P_FREE: u8 = 0;
/// Taking the request body: the header, then the pixels.
const P_COLLECT: u8 = 1;
/// The body is whole: the response HEAD, then the file.
const P_ANSWER: u8 = 2;

/// The provider's state, inside the module's.
#[repr(C)]
pub(super) struct Serve {
    /// `requests` (in[1]) and `answers` (out[1]); `-1` when not wired.
    pub(super) requests: i32,
    pub(super) answers: i32,
    /// `1 << code` for each `container` code this instance writes.
    served: u8,
    /// The request channel has ended.
    ended: bool,

    // ── the exchange being served ──
    phase: u8,
    container: u8,
    head_sent: bool,
    /// The PNG writer has written `IEND`.
    png_done: bool,
    hdr_len: u8,
    hdr: [u8; vr::HEADER],
    id: ExchangeId,
    /// Request-body bytes taken, inline ones included.
    received: u32,
    /// Request-body bytes the credit granted allows: the inline bytes plus
    /// every grant.
    allowed: u32,
    /// The whole body's length once the header is admitted, else 0.
    total: u32,
    /// Response-body bytes the requester has granted, and those sent.
    resp_credit: u32,
    sent: u32,
    /// Writer calls left this step.
    work: u32,

    // ── the CALLs held: each HEAD record whole, in a heap block ──
    queue: *mut u8,
    q_len: [u16; WAIT],
    q_seq: [u32; WAIT],
    q_id: [ExchangeId; WAIT],
    /// Response credit granted after the HEAD.
    q_credit: [u32; WAIT],
    next_seq: u32,

    /// The record being read, in a heap block so a record parsed from it can
    /// be acted on while the state is borrowed.
    rec: *mut u8,

    // ── records held for `answers` ──
    /// `out` holds a whole record for `out_id`: a response HEAD or BODY, or
    /// an ABORT once the HEAD is away.
    out_len: u32,
    out_id: ExchangeId,
    /// `ctl` likewise: a credit, a refusal or an abort, kept apart so it
    /// never waits behind a body.
    ctl_len: u32,
    ctl_id: ExchangeId,
    out: [u8; RECORD_MAX],
    ctl: [u8; CTL_MAX],
}

/// The bit of `container` code `c`.
const fn bit(c: u8) -> u8 {
    1 << c
}

/// Construct the provider: check the parameters of each file it may write,
/// allocate what every exchange shares. No surface: each exchange allocates
/// its own at its own size.
pub(super) unsafe fn new(s: &mut EncodeImageState) -> i32 {
    let sys = &*s.syscalls;
    let edges_ok = (1..=EDGE_MAX).contains(&s.max_width) && (1..=EDGE_MAX).contains(&s.max_height);
    let png = s.png_params(C_PNG).filter(|p| p.validate(0).is_ok());
    let jpeg = jpeg_params(s);
    let mut served = 0;
    if png.is_some() {
        served |= bit(C_PNG);
    }
    if bmp_params(s).is_some() {
        served |= bit(C_BMP);
    }
    if qoi_params(s).is_some() {
        served |= bit(C_QOI);
    }
    if jpeg.is_some() {
        served |= bit(C_JPEG);
    }
    // `container` is the answer to a request with no `accept`: it must be a
    // still this instance writes.
    let default_ok =
        matches!(s.container, C_PNG | C_BMP | C_QOI | C_JPEG) && served & bit(s.container) != 0;
    if !edges_ok || !default_ok {
        log(
            sys,
            1,
            b"[encode_image] E_PARAM: as a provider, container must be png, bmp, qoi or jpeg, with valid parameters",
        );
        return -22;
    }
    let sv = &mut s.serve;
    sv.served = served;
    sv.rec = alloc_zeroed(sys, RECORD_MAX);
    sv.queue = alloc_zeroed(sys, WAIT * RECORD_MAX);
    let mut ok = !sv.rec.is_null() && !sv.queue.is_null();
    if let Some(prm) = png {
        s.out_len = png_enc::out_capacity(prm.idat_size);
        s.rows_len = png_enc::rows_capacity(prm.max_width);
        s.z = alloc_zeroed(sys, core::mem::size_of::<Deflate>()) as *mut Deflate;
        s.out = alloc_zeroed(sys, s.out_len);
        s.rows = alloc_zeroed(sys, s.rows_len);
        ok &= !s.z.is_null()
            && (s.z as usize).is_multiple_of(core::mem::align_of::<Deflate>())
            && !s.out.is_null()
            && !s.rows.is_null();
        core::ptr::write(&mut s.writer, PngWriter::new(prm));
    }
    let mw = s.max_width as u32;
    let mut unit_cap = 0;
    if served & bit(C_BMP) != 0 {
        unit_cap = unit_cap.max(bmp_enc::unit_capacity(mw));
    }
    if served & bit(C_QOI) != 0 {
        unit_cap = unit_cap.max(qoi_enc::unit_capacity(mw));
    }
    if served & bit(C_JPEG) != 0 {
        unit_cap = unit_cap.max(jpeg_enc::unit_capacity());
    }
    if unit_cap > 0 {
        s.unit = alloc_zeroed(sys, unit_cap);
        s.unit_cap = unit_cap;
        ok &= !s.unit.is_null();
    }
    if !ok {
        log(
            sys,
            1,
            b"[encode_image] refusing to construct: heap too small for these parameters",
        );
        return -12;
    }
    if let Some(prm) = png {
        // An all-zero `Deflate` is a valid value; `reset` sets it up.
        if (*s.z).reset(prm.level, prm.window_bits).is_err() {
            log(sys, 1, Fault::Param.text());
            return -22;
        }
    }
    0
}

/// One step: take requests, answer the exchange being served, start the
/// next one held.
pub(super) unsafe fn step(s: &mut EncodeImageState) -> StepReturn {
    let sys = &*s.syscalls;
    let mut busy = false;
    for _ in 0..RECORDS_PER_STEP {
        // Each record owes at most one control record, so `ctl` is empty
        // before each is read.
        if !flush_ctl(s) {
            break;
        }
        let Some(n) = read_record(s) else {
            break;
        };
        busy = true;
        take(s, core::slice::from_raw_parts(s.serve.rec, n));
    }
    if !s.serve.ended && s.serve.ctl_len == 0 {
        let hup = stream_status(sys, s.serve.requests) != StreamStatus::Open;
        if hup && dev_channel_record_len(sys, s.serve.requests) <= 0 {
            s.serve.ended = true;
        }
    }
    s.serve.work = WORK_PER_STEP;
    busy |= answer(s);
    // The writer's step budget is spent: there is more to do now.
    busy |= s.serve.work == 0;
    // A held exchange that starts now is answered next.
    let phase = s.serve.phase;
    promote(s);
    busy |= s.serve.phase != phase;
    if s.serve.ended
        && s.serve.phase == P_FREE
        && s.serve.q_len.iter().all(|&l| l == 0)
        && s.serve.out_len == 0
        && s.serve.ctl_len == 0
    {
        return StepReturn::Done;
    }
    if busy {
        StepReturn::Burst
    } else {
        StepReturn::Continue
    }
}

/// Read the record at the head of `requests` into `rec`: its length, or
/// `None` when there is none. A record longer than any the contract allows is
/// read through and dropped.
unsafe fn read_record(s: &mut EncodeImageState) -> Option<usize> {
    let sys = &*s.syscalls;
    let ch = s.serve.requests;
    let len = dev_channel_record_len(sys, ch);
    if len <= 0 {
        return None;
    }
    let len = len as usize;
    if len > RECORD_MAX {
        let mut left = len;
        while left > 0 {
            let n = (sys.channel_read)(ch, s.serve.rec, left.min(RECORD_MAX));
            if n <= 0 {
                break;
            }
            left -= n as usize;
        }
        return None;
    }
    let n = (sys.channel_read)(ch, s.serve.rec, len);
    (n > 0).then_some(n as usize)
}

unsafe fn flush_ctl(s: &mut EncodeImageState) -> bool {
    let sv = &mut s.serve;
    if sv.ctl_len > 0
        && ((*s.syscalls).channel_write)(sv.answers, sv.ctl.as_ptr(), sv.ctl_len as usize) > 0
    {
        sv.ctl_len = 0;
    }
    sv.ctl_len == 0
}

unsafe fn flush_out(s: &mut EncodeImageState) -> bool {
    let sv = &mut s.serve;
    if sv.out_len > 0
        && ((*s.syscalls).channel_write)(sv.answers, sv.out.as_ptr(), sv.out_len as usize) > 0
    {
        sv.out_len = 0;
    }
    sv.out_len == 0
}

fn hold_ctl(sv: &mut Serve, id: ExchangeId, n: Option<usize>) {
    if let Some(n) = n {
        sv.ctl_len = n as u32;
        sv.ctl_id = id;
    }
}

/// Answer `id` with `why`, raised, with no body.
fn refuse(sv: &mut Serve, id: ExchangeId, why: u8) {
    let n = ex::write_refusal(&id, why, &mut sv.ctl);
    hold_ctl(sv, id, n);
}

/// End exchange `id` with an ABORT for `reason`.
fn abort_ctl(sv: &mut Serve, id: ExchangeId, reason: u8) {
    let n = ex::write_abort(&id, reason, &mut sv.ctl);
    hold_ctl(sv, id, n);
}

/// Act on one request-direction record.
unsafe fn take(s: &mut EncodeImageState, rec: &[u8]) {
    match parse_request::<Plain>(rec) {
        Ok(Record::Head(head)) => open(s, &head),
        Ok(Record::Body { id, flags, data }) => {
            if s.serve.phase != P_FREE && s.serve.id == id {
                if s.serve.phase == P_COLLECT {
                    take_body(s, data, flags & flag::MORE != 0);
                }
            } else if let Some(q) = queued(&s.serve, &id) {
                // No credit was granted to a held exchange.
                s.serve.q_len[q] = 0;
                abort_ctl(&mut s.serve, id, abort::CREDIT_OVERRUN);
            }
            // Any other id: an exchange already answered (its body need not
            // be read once the answer has ended it) or never opened.
        }
        Ok(Record::Abort { id, .. }) => {
            if s.serve.phase != P_FREE && s.serve.id == id {
                end(s);
            } else if let Some(q) = queued(&s.serve, &id) {
                s.serve.q_len[q] = 0;
            }
        }
        Ok(Record::Credit { id, bytes }) => {
            let sv = &mut s.serve;
            if sv.phase != P_FREE && sv.id == id {
                sv.resp_credit = sv.resp_credit.saturating_add(bytes);
            } else if let Some(q) = queued(sv, &id) {
                sv.q_credit[q] = sv.q_credit[q].saturating_add(bytes);
            }
        }
        Ok(_) => {}
        // A HEAD that breaks a rule (an op, a verb, its meta) still names its
        // exchange and is owed an answer.
        Err(_) => {
            if ex::record_kind(rec) == Some(ex::kind::HEAD) {
                if let Some(id) = ex::record_id(rec) {
                    refuse(&mut s.serve, id, outcome::REFUSED);
                }
            }
        }
    }
}

/// The held slot of exchange `id`.
fn queued(sv: &Serve, id: &ExchangeId) -> Option<usize> {
    (0..WAIT).find(|&q| sv.q_len[q] != 0 && sv.q_id[q] == *id)
}

/// A request HEAD: refuse it, serve it, hold it, or answer BUSY.
unsafe fn open(s: &mut EncodeImageState, head: &RequestHead<'_>) {
    // A repeat HEAD for an open exchange restarts it.
    if s.serve.phase != P_FREE && s.serve.id == head.id {
        end(s);
    }
    if let Some(q) = queued(&s.serve, &head.id) {
        s.serve.q_len[q] = 0;
    }
    if container_of(&s.serve, head, s.container).is_none() {
        refuse(&mut s.serve, head.id, outcome::REFUSED);
        return;
    }
    if s.serve.phase == P_FREE && s.serve.q_len.iter().all(|&l| l == 0) {
        activate(s, head, 0);
        return;
    }
    let sv = &mut s.serve;
    let Some(q) = (0..WAIT).find(|&q| sv.q_len[q] == 0) else {
        refuse(sv, head.id, outcome::BUSY);
        return;
    };
    // The record is this HEAD whole, so it fits a slot.
    let rec = core::slice::from_raw_parts(sv.rec, RECORD_MAX);
    let len = ex::RECORD_MAX.min(head_len(head));
    core::ptr::copy_nonoverlapping(rec.as_ptr(), sv.queue.add(q * RECORD_MAX), len);
    sv.q_len[q] = len as u16;
    sv.q_id[q] = head.id;
    sv.q_credit[q] = 0;
    sv.q_seq[q] = sv.next_seq;
    sv.next_seq = sv.next_seq.wrapping_add(1);
}

/// The length of the record `head` was parsed from.
fn head_len(head: &RequestHead<'_>) -> usize {
    HDR + ex::REQ_HEAD_FIXED
        + head.target.len()
        + head.meta.len()
        + head.peer.len()
        + head.body.len()
}

/// The file a request asks for, or `None` when it is not one this instance
/// answers: a CALL of a `VideoRaster` record whose `accept`, if any, names a
/// file it writes. `default` answers a request with no `accept`.
fn container_of(sv: &Serve, head: &RequestHead<'_>, default: u8) -> Option<u8> {
    if head.op != op::CALL || head.flags & flag::BROADCAST != 0 {
        return None;
    }
    let ty = trim(
        head.content_type()
            .split(|&c| c == b';')
            .next()
            .unwrap_or(&[]),
    );
    if !ty.eq_ignore_ascii_case(vr::MEDIA_TYPE.as_bytes()) {
        return None;
    }
    let Some(accept) = ex::meta_get(head.meta, ex::META_ACCEPT) else {
        return Some(default);
    };
    for entry in accept.split(|&c| c == b',') {
        let ty = trim(entry.split(|&c| c == b';').next().unwrap_or(&[]));
        let c = if ty.eq_ignore_ascii_case(b"image/png") {
            C_PNG
        } else if ty.eq_ignore_ascii_case(b"image/bmp") {
            C_BMP
        } else if ty.eq_ignore_ascii_case(b"image/qoi") {
            C_QOI
        } else if ty.eq_ignore_ascii_case(b"image/jpeg") {
            C_JPEG
        } else if ty == b"*/*" || ty.eq_ignore_ascii_case(b"image/*") {
            default
        } else {
            continue;
        };
        if sv.served & bit(c) != 0 {
            return Some(c);
        }
    }
    None
}

/// Serve `head` now, with `extra` response credit granted since it came.
unsafe fn activate(s: &mut EncodeImageState, head: &RequestHead<'_>, extra: u32) {
    let Some(c) = container_of(&s.serve, head, s.container) else {
        refuse(&mut s.serve, head.id, outcome::REFUSED);
        return;
    };
    let sv = &mut s.serve;
    sv.phase = P_COLLECT;
    sv.container = c;
    sv.head_sent = false;
    sv.png_done = false;
    sv.hdr_len = 0;
    sv.id = head.id;
    sv.received = 0;
    // The inline bytes come unasked.
    sv.allowed = head.body.len() as u32;
    sv.total = 0;
    sv.resp_credit = head.resp_credit.saturating_add(extra);
    sv.sent = 0;
    take_body(s, head.body, head.flags & flag::MORE != 0);
}

/// Serve the oldest held CALL once nothing is being served.
unsafe fn promote(s: &mut EncodeImageState) {
    let sv = &mut s.serve;
    if sv.phase != P_FREE || sv.ctl_len != 0 {
        return;
    }
    let mut pick: Option<usize> = None;
    for q in 0..WAIT {
        if sv.q_len[q] != 0 {
            let older = match pick {
                // Sequence numbers wrap; held ones are within `WAIT` of
                // each other.
                Some(p) => (sv.q_seq[q].wrapping_sub(sv.q_seq[p]) as i32) < 0,
                None => true,
            };
            if older {
                pick = Some(q);
            }
        }
    }
    let Some(q) = pick else {
        return;
    };
    let rec = core::slice::from_raw_parts(sv.queue.add(q * RECORD_MAX), sv.q_len[q] as usize);
    let extra = sv.q_credit[q];
    sv.q_len[q] = 0;
    if let Ok(Record::Head(head)) = parse_request::<Plain>(rec) {
        activate(s, &head, extra);
    }
}

/// Take request-body bytes for the exchange being served: the header, then
/// the pixels into its surface; then the answer once the body has ended, or
/// the next window of credit.
unsafe fn take_body(s: &mut EncodeImageState, data: &[u8], more: bool) {
    let id = s.serve.id;
    let before = u64::from(s.serve.received);
    let received = before + data.len() as u64;
    if received > u64::from(s.serve.allowed) {
        // Bytes past the credit granted: the requester broke the flow rule,
        // and the exchange ends.
        end(s);
        abort_ctl(&mut s.serve, id, abort::CREDIT_OVERRUN);
        return;
    }
    let mut d = data;
    let have = usize::from(s.serve.hdr_len);
    if have < vr::HEADER {
        let n = (vr::HEADER - have).min(d.len());
        s.serve.hdr[have..have + n].copy_from_slice(&d[..n]);
        s.serve.hdr_len += n as u8;
        d = &d[n..];
        if usize::from(s.serve.hdr_len) == vr::HEADER {
            let why = admit(s);
            if why != outcome::OK {
                end(s);
                refuse(&mut s.serve, id, why);
                return;
            }
        }
    }
    if !d.is_empty() {
        // Where `d` starts among the pixels.
        let at = (received - d.len() as u64) as usize - vr::HEADER;
        let len = s.serve.total as usize - vr::HEADER;
        if at + d.len() > len {
            // Longer than its header says: malformed.
            end(s);
            refuse(&mut s.serve, id, outcome::FAILED);
            return;
        }
        core::ptr::copy_nonoverlapping(d.as_ptr(), s.frame.add(at), d.len());
    }
    s.serve.received = received as u32;
    let sv = &mut s.serve;
    if !more {
        if sv.total == 0 || sv.received != sv.total {
            // The body ended short of its header, or before one.
            end(s);
            refuse(&mut s.serve, id, outcome::FAILED);
            return;
        }
        sv.phase = P_ANSWER;
        return;
    }
    // The next window, up to one byte past the body's length once that is
    // known, so a body that is too long is seen to be rather than left
    // waiting for credit.
    let ceiling = if sv.total == 0 {
        WINDOW
    } else {
        sv.total.saturating_add(1)
    };
    let outstanding = sv.allowed - sv.received;
    if outstanding < WINDOW / 2 && sv.allowed < ceiling {
        let grant = (WINDOW - outstanding).min(ceiling - sv.allowed);
        sv.allowed += grant;
        let n = ex::write_credit(&id, grant, &mut sv.ctl);
        hold_ctl(sv, id, n);
    }
}

/// Admit the body's header: a whole surface within `max_width` ×
/// `max_height`. Allocate the surface at its size and start the writer, so a
/// file this instance cannot write is refused before any pixel moves.
/// Answers `outcome::OK`, or the outcome to refuse with.
unsafe fn admit(s: &mut EncodeImageState) -> u8 {
    let Ok(h) = vr::Header::decode(&s.serve.hdr) else {
        return outcome::FAILED;
    };
    if h.surface_w > s.max_width || h.surface_h > s.max_height {
        return outcome::TOO_LARGE;
    }
    if h != vr::Header::whole(h.surface_w, h.surface_h, h.format) {
        return outcome::FAILED;
    }
    let Some(bpp) = vr::bytes_per_pixel(h.format) else {
        return outcome::FAILED;
    };
    let (w, ht) = (h.surface_w as u32, h.surface_h as u32);
    let len = w as usize * ht as usize * bpp;
    let why = start_writer(s, w, ht, h.format, len);
    if why != outcome::OK {
        return why;
    }
    // Every byte of the surface is written before the writer reads it.
    s.frame = ((*s.syscalls).heap_alloc)(len as u32);
    if s.frame.is_null() {
        log(
            &*s.syscalls,
            2,
            b"[encode_image] the heap cannot hold this surface: TOO_LARGE",
        );
        return outcome::TOO_LARGE;
    }
    s.first = Some((h.surface_w, h.surface_h, h.format));
    s.serve.total = (vr::HEADER + len) as u32;
    outcome::OK
}

/// Make the exchange's writer anew and start it on a `w`×`h` frame of `len`
/// bytes in `format`. The writer reads no pixel until it is stepped.
unsafe fn start_writer(s: &mut EncodeImageState, w: u32, h: u32, format: u8, len: usize) -> u8 {
    let rgba = format == vr::FORMAT_RGBA8;
    match s.serve.container {
        C_PNG => {
            let Some(prm) = s.png_params(C_PNG) else {
                return outcome::FAILED;
            };
            if (*s.z).reset(prm.level, prm.window_bits).is_err() {
                return outcome::FAILED;
            }
            s.writer = PngWriter::new(prm);
            let f = if rgba { Format::Rgba8 } else { Format::Rgb565 };
            if s.writer.frame_ready(w, h, f).is_err() {
                return outcome::FAILED;
            }
        }
        C_BMP => {
            let Some(p) = bmp_params(s) else {
                return outcome::FAILED;
            };
            let mut wr = BmpWriter::new(p);
            // `rgb565` files are written of RGB565 pixels alone [sf r01 §3.2].
            if wr.start(w, h, rgba).is_err() {
                return outcome::REFUSED;
            }
            s.simple = Simple::Bmp(wr);
        }
        C_QOI => {
            let Some(p) = qoi_params(s) else {
                return outcome::FAILED;
            };
            let mut wr = QoiWriter::new(p);
            wr.start(w, h, rgba);
            s.simple = Simple::Qoi(wr);
        }
        _ => {
            let Some(p) = jpeg_params(s) else {
                return outcome::FAILED;
            };
            let optimal = p.huffman == Huffman::Optimal;
            // [jpeg r01 §3.3], checked before the store is sized by it.
            if optimal && w * h > p.optimal_max_pixels {
                return outcome::TOO_LARGE;
            }
            let n = JpegWriter::coef_len(&p, w, h);
            if n > 0 {
                s.jpeg_coef = alloc_zeroed(&*s.syscalls, 2 * n) as *mut i16;
                if s.jpeg_coef.is_null() || !(s.jpeg_coef as usize).is_multiple_of(2) {
                    return outcome::TOO_LARGE;
                }
                s.jpeg_coef_len = n;
            }
            let mut wr = JpegWriter::new(p);
            match wr.start(w, h, rgba, len, n) {
                Ok(()) => {}
                Err(FrameError::TooLarge) => return outcome::TOO_LARGE,
                Err(_) => return outcome::FAILED,
            }
            s.simple = Simple::Jpeg(wr);
        }
    }
    s.unit_len = 0;
    s.unit_off = 0;
    s.writing = true;
    outcome::OK
}

/// End the exchange being served: free its surface and store, drop what is
/// held for it. Nothing further is written for it.
unsafe fn end(s: &mut EncodeImageState) {
    let sys = &*s.syscalls;
    if !s.frame.is_null() {
        (sys.heap_free)(s.frame);
        s.frame = core::ptr::null_mut();
    }
    if !s.jpeg_coef.is_null() {
        (sys.heap_free)(s.jpeg_coef as *mut u8);
        s.jpeg_coef = core::ptr::null_mut();
        s.jpeg_coef_len = 0;
    }
    s.first = None;
    s.simple = Simple::None;
    s.writing = false;
    s.unit_len = 0;
    s.unit_off = 0;
    let sv = &mut s.serve;
    let id = sv.id;
    sv.phase = P_FREE;
    if sv.out_len > 0 && sv.out_id == id {
        sv.out_len = 0;
    }
    if sv.ctl_len > 0 && sv.ctl_id == id {
        sv.ctl_len = 0;
    }
}

/// Write the exchange's next records. True when one was written.
unsafe fn answer(s: &mut EncodeImageState) -> bool {
    let mut wrote = false;
    for _ in 0..ANSWERS_PER_STEP {
        if !flush_ctl(s) || !flush_out(s) {
            return wrote;
        }
        if s.serve.phase == P_COLLECT && s.serve.ended {
            // The rest of the body can no longer come.
            let id = s.serve.id;
            end(s);
            abort_ctl(&mut s.serve, id, abort::PEER_GONE);
            continue;
        }
        if s.serve.phase != P_ANSWER || !compose(s) {
            break;
        }
        wrote = true;
    }
    flush_ctl(s);
    flush_out(s);
    wrote
}

/// Compose the exchange's next record into `out`: its HEAD, then BODY
/// records as far as the record, the credit and the writer reach. False
/// when there is nothing to write now.
unsafe fn compose(s: &mut EncodeImageState) -> bool {
    let id = s.serve.id;
    if !s.serve.head_sent {
        let sv = &mut s.serve;
        let (sub, sub_len) = subtype(sv.container);
        let mut meta = [0u8; 48];
        let mut w = ex::MetaWriter::new(&mut meta);
        w.begin(ex::META_CONTENT_TYPE);
        w.push(b"image/");
        w.push(&sub[..sub_len]);
        w.end();
        let Some(ml) = w.finish() else {
            return false;
        };
        let mut h = ResponseHead::answer(id, outcome::OK, &meta[..ml], &[]);
        h.flags = flag::MORE;
        let Some(n) = ex::write_response_head::<Plain>(&h, &mut sv.out) else {
            return false;
        };
        sv.out_len = n as u32;
        sv.out_id = id;
        sv.head_sent = true;
        return true;
    }
    let credit = s.serve.resp_credit.saturating_sub(s.serve.sent);
    let room = (BODY_MAX as u32).min(credit) as usize;
    let mut filled = 0usize;
    let mut last = false;
    loop {
        let avail = available(s);
        if !avail.is_empty() {
            if filled == room {
                break;
            }
            let n = avail.len().min(room - filled);
            s.serve.out[HDR + filled..HDR + filled + n].copy_from_slice(&avail[..n]);
            consume(s, n);
            filled += n;
            continue;
        }
        if finished(s) {
            last = true;
            break;
        }
        if s.serve.work == 0 {
            break;
        }
        s.serve.work -= 1;
        if !produce(s) {
            // A writer that fails after its HEAD went out: the requester
            // holds part of an answer that is not whole.
            end(s);
            let sv = &mut s.serve;
            if let Some(n) = ex::write_abort(&id, abort::FAILED, &mut sv.out) {
                sv.out_len = n as u32;
                sv.out_id = id;
            }
            return true;
        }
    }
    if filled == 0 && !last {
        if s.serve.ended && credit == 0 && !available(s).is_empty() {
            // Bytes held back for credit that cannot come now the request
            // channel has ended.
            end(s);
            abort_ctl(&mut s.serve, id, abort::PEER_GONE);
            return true;
        }
        return false;
    }
    let flags = if last { 0 } else { flag::MORE };
    let Some(n) = ex::seal_body(&id, flags, filled, &mut s.serve.out) else {
        return false;
    };
    s.serve.sent += filled as u32;
    if last {
        // The exchange is done once this record is held: free it first, since
        // ending it drops what is held for it.
        end(s);
    }
    s.serve.out_len = n as u32;
    s.serve.out_id = id;
    true
}

/// The writer's bytes not yet sent.
unsafe fn available<'a>(s: &EncodeImageState) -> &'a [u8] {
    if s.serve.container == C_PNG {
        let out = core::slice::from_raw_parts(s.out, s.out_len);
        let p = s.writer.pending(out);
        core::slice::from_raw_parts(p.as_ptr(), p.len())
    } else {
        core::slice::from_raw_parts(s.unit.add(s.unit_off), s.unit_len - s.unit_off)
    }
}

/// `n` bytes of [`available`] were sent.
fn consume(s: &mut EncodeImageState, n: usize) {
    if s.serve.container == C_PNG {
        s.writer.drained(n);
    } else {
        s.unit_off += n;
    }
}

/// Whether the file is written whole.
fn finished(s: &EncodeImageState) -> bool {
    if s.serve.container == C_PNG {
        s.serve.png_done
    } else {
        !s.writing
    }
}

/// Run the writer once: a PNG step or a simple writer's unit. False on a
/// terminal writer error.
unsafe fn produce(s: &mut EncodeImageState) -> bool {
    if s.serve.container == C_PNG {
        match run_writer(s) {
            Status::Failed(_) => return false,
            Status::Finished => s.serve.png_done = true,
            Status::Ready | Status::Working | Status::NeedDrain => {}
        }
        return true;
    }
    match next_unit(s) {
        Some(n) => {
            s.unit_len = n;
            s.unit_off = 0;
        }
        None => s.writing = false,
    }
    true
}

/// The media subtype of `container`'s file, as bytes and their length.
const fn subtype(c: u8) -> ([u8; 4], usize) {
    match c {
        C_BMP => (*b"bmp\0", 3),
        C_QOI => (*b"qoi\0", 3),
        C_JPEG => (*b"jpeg", 4),
        _ => (*b"png\0", 3),
    }
}

fn trim(b: &[u8]) -> &[u8] {
    let start = b
        .iter()
        .position(|c| !c.is_ascii_whitespace())
        .unwrap_or(b.len());
    let end = b
        .iter()
        .rposition(|c| !c.is_ascii_whitespace())
        .map_or(start, |e| e + 1);
    &b[start..end]
}
