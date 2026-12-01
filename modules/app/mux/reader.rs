//! The record reader: each track port's byte stream, in any split, parsed
//! with the encoded-media contract's own `parse` and `Sequence`
//! (`abi::contracts::encoded`) and reported to the muxer core
//! (`modules/common/mkv_mux.rs`) as events.
//!
//! Payloads are never held whole here: a record header (at most 18 bytes) is
//! gathered in a carry, a `STREAM` config goes straight into the core's
//! description area, and `UNIT` payload bytes straight into the port's queue.
//! When the queue is full the reader stops taking bytes (backpressure,
//! [spec r01 §7.4 D-38]). After the core has ended a port, its bytes are read
//! and discarded (§2.3).

use fluxor_abi::contracts::encoded as enc;

use super::mkv_mux::{self as mm, Desc, Mux};

/// Most ports the reader serves: the larger of the two cores' bounds.
pub const MAX_PORTS: usize = mm::MAX_PORTS;

/// What a muxer core takes from the reader: the events of each port's record
/// stream. The Matroska core (`mkv_mux`) and the MP4 core (`mp4_mux`) both
/// implement it, so one reader serves either container.
pub trait Sink {
    /// The port's further bytes are read and discarded.
    fn port_ended(&self, port: usize) -> bool;
    /// The whole mux has stopped (refused): every byte is discarded.
    fn halted(&self) -> bool;
    /// A contract fault on the port.
    fn fault(&mut self, port: usize);
    /// `END`, or the port's producer has hung up.
    fn end_input(&mut self, port: usize);
    /// Where a `STREAM` record (header, then config) is gathered.
    fn stream_area<'m>(&self, mem: &'m mut [u8], port: usize) -> Option<&'m mut [u8]>;
    /// A whole `STREAM` the contract admits, in sequence.
    fn on_stream(&mut self, mem: &mut [u8], port: usize, d: Desc, cfg_len: u32);
    /// Whether a new unit may begin (backpressure).
    fn unit_room(&self, port: usize) -> bool;
    /// A `UNIT` fragment header the contract admits.
    fn on_fragment(&mut self, port: usize, flags: u8, pts: i64, pts_minus_dts: i32);
    /// Fragment payload bytes; how many were taken (0: full, retry).
    fn payload(&mut self, mem: &mut [u8], port: usize, data: &[u8]) -> usize;
    /// The fragment's payload is complete.
    fn fragment_end(&mut self, mem: &mut [u8], port: usize);
}

impl Sink for super::mp4_mux::Mp4 {
    fn port_ended(&self, port: usize) -> bool {
        Self::port_ended(self, port)
    }
    fn halted(&self) -> bool {
        Self::halted(self)
    }
    fn fault(&mut self, port: usize) {
        Self::fault(self, port)
    }
    fn end_input(&mut self, port: usize) {
        Self::end_input(self, port)
    }
    fn stream_area<'m>(&self, mem: &'m mut [u8], port: usize) -> Option<&'m mut [u8]> {
        Self::stream_area(self, mem, port)
    }
    fn on_stream(&mut self, mem: &mut [u8], port: usize, d: Desc, cfg_len: u32) {
        Self::on_stream(self, mem, port, d, cfg_len)
    }
    fn unit_room(&self, port: usize) -> bool {
        Self::unit_room(self, port)
    }
    fn on_fragment(&mut self, port: usize, flags: u8, pts: i64, pts_minus_dts: i32) {
        Self::on_fragment(self, port, flags, pts, pts_minus_dts)
    }
    fn payload(&mut self, mem: &mut [u8], port: usize, data: &[u8]) -> usize {
        Self::payload(self, mem, port, data)
    }
    fn fragment_end(&mut self, mem: &mut [u8], port: usize) {
        Self::fragment_end(self, mem, port)
    }
}

impl Sink for Mux {
    fn port_ended(&self, port: usize) -> bool {
        Mux::port_ended(self, port)
    }
    fn halted(&self) -> bool {
        self.refusal().is_some()
    }
    fn fault(&mut self, port: usize) {
        Mux::fault(self, port)
    }
    fn end_input(&mut self, port: usize) {
        Mux::end_input(self, port)
    }
    fn stream_area<'m>(&self, mem: &'m mut [u8], port: usize) -> Option<&'m mut [u8]> {
        Mux::stream_area(self, mem, port)
    }
    fn on_stream(&mut self, mem: &mut [u8], port: usize, d: Desc, cfg_len: u32) {
        Mux::on_stream(self, mem, port, d, cfg_len)
    }
    fn unit_room(&self, port: usize) -> bool {
        Mux::unit_room(self, port)
    }
    fn on_fragment(&mut self, port: usize, flags: u8, pts: i64, pts_minus_dts: i32) {
        Mux::on_fragment(self, port, flags, pts, pts_minus_dts)
    }
    fn payload(&mut self, mem: &mut [u8], port: usize, data: &[u8]) -> usize {
        Mux::payload(self, mem, port, data)
    }
    fn fragment_end(&mut self, mem: &mut [u8], port: usize) {
        Mux::fragment_end(self, mem, port)
    }
}

// The core's copy of the wire values [spec r01 §2.1], pinned to the contract.
const _: () = {
    assert!(mm::CODEC_PCMU == enc::CODEC_PCMU && mm::CODEC_AAC == enc::CODEC_AAC);
    assert!(mm::CODEC_MP3 == enc::CODEC_MP3 && mm::CODEC_OPUS == enc::CODEC_OPUS);
    assert!(mm::CODEC_H264 == enc::CODEC_H264 && mm::CODEC_H265 == enc::CODEC_H265);
    assert!(mm::CODEC_VP8 == enc::CODEC_VP8 && mm::CODEC_PCMA == enc::CODEC_PCMA);
    assert!(mm::PACKING_RAW == enc::PACKING_RAW && mm::PACKING_FRAMED == enc::PACKING_FRAMED);
    assert!(mm::PACKING_ANNEXB == enc::PACKING_ANNEXB);
    assert!(mm::PACKING_LENGTH_PREFIXED == enc::PACKING_LENGTH_PREFIXED);
    assert!(mm::FLAG_KEY == enc::FLAG_KEY && mm::FLAG_CONTINUES == enc::FLAG_CONTINUES);
    assert!(mm::FLAG_TRUNCATED == enc::FLAG_TRUNCATED);
    assert!(mm::STREAM_HEADER == enc::STREAM_HEADER);
};

/// Where a port's parser is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rx {
    /// Gathering a record header in the carry.
    Hdr,
    /// Copying a `STREAM` config into the core: (bytes left, total).
    Config(u32, u32),
    /// A `UNIT` fragment's payload: bytes left.
    Payload(u32),
}

#[derive(Clone, Copy)]
struct PortRx {
    rx: Rx,
    hdr: [u8; enc::UNIT_HEADER],
    hdr_len: u8,
    hdr_need: u8,
    seq: enc::Sequence,
    /// Inside a fragmented unit (a fragment with `CONTINUES` was admitted).
    in_unit: bool,
}

impl PortRx {
    const fn new() -> Self {
        PortRx {
            rx: Rx::Hdr,
            hdr: [0; enc::UNIT_HEADER],
            hdr_len: 0,
            hdr_need: 0,
            seq: enc::Sequence::new(),
            in_unit: false,
        }
    }
}

/// One parser per track port.
pub struct Reader {
    ports: [PortRx; MAX_PORTS],
}

impl Default for Reader {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader {
    pub const fn new() -> Self {
        Reader {
            ports: [PortRx::new(); MAX_PORTS],
        }
    }

    /// Take bytes of `port`'s record stream. Returns how many were taken;
    /// fewer than offered means the port's queue is full: offer the rest
    /// again after [`Mux::step`] has emitted.
    pub fn push<S: Sink>(
        &mut self,
        mux: &mut S,
        mem: &mut [u8],
        port: usize,
        data: &[u8],
    ) -> usize {
        if port >= MAX_PORTS {
            return data.len();
        }
        let mut i = 0;
        while i < data.len() {
            if mux.port_ended(port) || mux.halted() {
                // Read and discarded, so the producer is never blocked (§2.3).
                return data.len();
            }
            let r = &mut self.ports[port];
            match r.rx {
                Rx::Hdr => {
                    if r.hdr_len == 0 {
                        r.hdr_need = match data[i] {
                            enc::KIND_STREAM => enc::STREAM_HEADER as u8,
                            enc::KIND_UNIT => enc::UNIT_HEADER as u8,
                            enc::KIND_END => enc::END_LEN as u8,
                            _ => 0,
                        };
                        if r.hdr_need == 0 {
                            // UnknownKind: a contract fault (§9).
                            mux.fault(port);
                            continue;
                        }
                    }
                    let n = ((r.hdr_need - r.hdr_len) as usize).min(data.len() - i);
                    let at = r.hdr_len as usize;
                    r.hdr[at..at + n].copy_from_slice(&data[i..i + n]);
                    r.hdr_len += n as u8;
                    i += n;
                    if r.hdr_len == r.hdr_need && !self.header(mux, mem, port) {
                        // Blocked: give the header's last byte back, so the
                        // caller offers it again once the queue has room.
                        self.ports[port].hdr_len -= 1;
                        return i - 1;
                    }
                }
                Rx::Config(left, total) => {
                    let n = (left as usize).min(data.len() - i);
                    let Some(area) = mux.stream_area(mem, port) else {
                        mux.end_input(port);
                        continue;
                    };
                    let at = enc::STREAM_HEADER + (total - left) as usize;
                    area[at..at + n].copy_from_slice(&data[i..i + n]);
                    i += n;
                    let left = left - n as u32;
                    r.rx = Rx::Config(left, total);
                    if left == 0 {
                        self.stream(mux, mem, port, total);
                    }
                }
                Rx::Payload(left) => {
                    let n = (left as usize).min(data.len() - i);
                    let took = mux.payload(mem, port, &data[i..i + n]);
                    if took == 0 {
                        return i;
                    }
                    i += took;
                    let left = left - took as u32;
                    r.rx = Rx::Payload(left);
                    if left == 0 {
                        r.rx = Rx::Hdr;
                        mux.fragment_end(mem, port);
                    }
                }
            }
        }
        i
    }

    /// A record header is gathered. `false`: blocked, retry later.
    fn header<S: Sink>(&mut self, mux: &mut S, mem: &mut [u8], port: usize) -> bool {
        let r = &mut self.ports[port];
        let hdr = r.hdr;
        r.hdr_len = 0;
        match hdr[0] {
            enc::KIND_END => {
                // END, or END inside a unit (a Sequence fault): the port ends
                // either way (§9, §7.5).
                if r.seq.admit(&enc::Record::End).is_err() {
                    mux.fault(port);
                } else {
                    mux.end_input(port);
                }
            }
            enc::KIND_STREAM => {
                let cfg_len = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
                if cfg_len as usize > mm::CONFIG_MAX {
                    // D-4: a config over 65536 bytes is a fault.
                    mux.fault(port);
                    return true;
                }
                let Some(area) = mux.stream_area(mem, port) else {
                    // After a stored unit a STREAM ends the port (D-45); inside
                    // a unit it is a Sequence fault. The port ends either way.
                    let probe = enc::Stream {
                        codec: hdr[1],
                        packing: hdr[2],
                        channels: hdr[3],
                        clock_rate: 1,
                        config: &[],
                    };
                    if r.seq.admit(&enc::Record::Stream(probe)).is_err() {
                        mux.fault(port);
                    } else {
                        mux.end_input(port);
                    }
                    return true;
                };
                area[..enc::STREAM_HEADER].copy_from_slice(&hdr[..enc::STREAM_HEADER]);
                r.rx = Rx::Config(cfg_len, cfg_len);
                if cfg_len == 0 {
                    self.stream(mux, mem, port, 0);
                }
            }
            _ => {
                // UNIT. Its header is checked by the contract's own parser
                // with the 18-byte carry as capacity: the payload goes straight
                // into the queue, so `Oversize` here only says a payload
                // follows (D-3).
                match enc::parse(&hdr, enc::UNIT_HEADER) {
                    enc::Parse::Fault(enc::Fault::Oversize) | enc::Parse::Record { .. } => {}
                    _ => {
                        mux.fault(port);
                        return true;
                    }
                }
                let mut pts = [0u8; 8];
                pts.copy_from_slice(&hdr[6..14]);
                let unit = enc::Unit {
                    flags: hdr[1],
                    pts: i64::from_le_bytes(pts),
                    pts_minus_dts: i32::from_le_bytes([hdr[14], hdr[15], hdr[16], hdr[17]]),
                    payload: &[],
                };
                if !r.in_unit && r.seq.is_open() && !mux.unit_room(port) {
                    // A new unit needs room for its metadata: wait.
                    r.hdr_len = enc::UNIT_HEADER as u8;
                    return false;
                }
                if r.seq.admit(&enc::Record::Unit(unit)).is_err() {
                    mux.fault(port);
                    return true;
                }
                r.in_unit = !unit.is_last();
                mux.on_fragment(port, unit.flags, unit.pts, unit.pts_minus_dts);
                let len = u32::from_le_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]);
                if len == 0 {
                    mux.fragment_end(mem, port);
                } else {
                    r.rx = Rx::Payload(len);
                }
            }
        }
        true
    }

    /// A `STREAM` record is whole in the core's description area.
    fn stream<S: Sink>(&mut self, mux: &mut S, mem: &mut [u8], port: usize, cfg_len: u32) {
        let r = &mut self.ports[port];
        r.rx = Rx::Hdr;
        let Some(area) = mux.stream_area(mem, port) else {
            mux.end_input(port);
            return;
        };
        let rec = &area[..enc::STREAM_HEADER + cfg_len as usize];
        let desc = match enc::parse(rec, mm::PRIV_CAP) {
            enc::Parse::Record {
                record: enc::Record::Stream(s),
                ..
            } => {
                if r.seq.admit(&enc::Record::Stream(s)).is_err() {
                    None
                } else {
                    Some(Desc {
                        codec: s.codec,
                        packing: s.packing,
                        channels: s.channels,
                        clock_rate: s.clock_rate,
                    })
                }
            }
            // BadStream: `stream_is_valid` refuses it.
            _ => None,
        };
        match desc {
            Some(d) => mux.on_stream(mem, port, d, cfg_len),
            None => mux.fault(port),
        }
    }
}
