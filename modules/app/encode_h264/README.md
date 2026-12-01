# `encode_h264` — H.264 Constrained Baseline encoder

**Not published:** the manifest's `[publish] withheld` keeps this module out
of published bundles; it builds and runs in-tree.

`VideoRaster` frames in, H.264 out as the fluxor encoded-media record stream
(`abi::contracts::encoded`: `STREAM`, `UNIT`, `END`). Produced under the
`h264_enc` clean room (`.context/clean_room/h264_enc/`, released
specification r02, cited as `[spec r02 §x.y]`). The encoder is the shared
core `modules/common/h264_enc.rs` (with its files under
`modules/common/h264_enc/`); this module is the fluxor wrapper: raster
assembly (`modules/common/raster_surface.rs`), control records, record
framing and backpressure.

The output is a pure function of the parameters, the assembled frames and
the control records with their positions [spec r02 §14]. It never depends on
how frames were split into regions or reads, on step slicing (one macroblock
row of work per step, [spec r02 §15.2]) or on how fast the consumer drains,
and it is the same on bcm2712, wasm and linux.

What it writes: Constrained Baseline (profile 66, constraint_set0 and 1),
frames only, I and P slices, CAVLC, one reference frame, deblocking on.
Presets `fast` (Intra 16x16, diamond search, half-sample refinement),
`balanced` (adds Intra 4x4, hexagon search, quarter-sample refinement) and
`thorough` (adds P_L0_L0_16x8, P_L0_L0_8x16 and P_8x8 with 8x8
sub-macroblocks). P_Skip exactly when the coded alternative would carry no
residual; unchanged macroblocks skip by the static rule. Rate control `cqp`,
`cbr` (HRD-conformant, `cbr_flag = 0`, a buffering period and picture timing
in every access unit) and `vbr` (constant QP under a peak-rate HRD). Every
access unit is held to its level's MinCR cap by a re-coding ladder. The level
is chosen automatically (or checked, when explicit) against Table A-1 and the
Baseline limits it inherits. Intra refresh sweeps a band of columns with a
clean-region vector limit, so a decoder joining at a sweep start outputs
exactly the encoder's pictures from the recovery point on (recovery point
SEI, SPS and PPS at every sweep start). SPS and PPS go in band before every
IDR in both packings.

Builds for bcm2712, wasm and linux. No rp2350 build: four 4:2:0 picture
slots and an RGBA surface do not fit an MCU, and no MCU workload names a
video encoder (rfc_encode E4 target rule).

## Ports

| Port | Direction | Content | Carries |
| --- | --- | --- | --- |
| `pixels` | in (0) | `VideoRaster` | Frames as bands or damage regions, RGB565 or RGBA8; `width`/`height` bound to `max_width`/`max_height` |
| `control` | in (1), optional | `OctetStream` | Positioned control records (interim wire form below) |
| `encoded` | out (0) | `VideoEncoded` | codec `h264`, packing `annexb` or `length_prefixed` (avcC), 90 kHz clock, one unit per frame fragmented at NAL boundaries to `max_payload` |

The input ends (and the module finishes, after `END`) when a read finds
nothing, the producer has hung up and nothing is buffered. Input that ends
before any frame writes nothing: there is no `STREAM` to end.

A surface outside 2–4096 pixels, larger than `max_width` × `max_height`, or
for which no level qualifies is refused frame by frame (a fault is logged,
nothing is written, the stream goes on and the clock steps as for a coded
frame) [spec r02 §2.1]. A damage frame with no retained surface of its
geometry is discarded the same way [spec r02 §3.1].

### Control records

The specification fixes what the records mean [spec r02 §12.4]; their wire
form is to be fluxor's `EncodeControl` contract (rfc_encode F6), which does
not exist yet. Until it does, `control` takes this interim 16-byte
little-endian record:

| Bytes | Field |
| --- | --- |
| 0 | kind: 1 force IDR, 2 set bitrate, 3 set frame rate, 4 horizon |
| 1–3 | zero |
| 4–7 | `n`: the input frame index the record applies at (u32) |
| 8–11 | bitrate in bit/s, or the frame rate's numerator (u32) |
| 12–15 | the frame rate's denominator (u32) |

Frame `n` is not coded until the control stream has passed it (a record
beyond `n`, or a horizon at or beyond `n`), so the records applying to each
frame are a function of the inputs alone [spec r02 §2.1]. An unwired port,
or a control stream that has hung up, passes every frame. A late record
applies at the next frame to be coded.

## Parameters [spec r02 §2.2]

| Id | Name | Default | Meaning |
| --- | --- | --- | --- |
| 1 | `preset` | `balanced` | `fast`, `balanced`, `thorough` [spec r02 §13] |
| 2 | `rate_control` | `cqp` | `cqp`, `cbr`, `vbr` [spec r02 §11] |
| 3 | `qp_i` | 24 | IDR QP (`cqp`; base QP in `vbr`) |
| 4 | `qp_p` | 26 | P QP (`cqp`; base QP in `vbr`) |
| 5 | `bitrate` | — | `cbr` target, 1000 – 960 000 000 bit/s (required in `cbr`) |
| 6 | `max_bitrate` | `cbr`: = `bitrate` | The HRD rate (required in `vbr`) |
| 7 | `buffer_size` | — | CPB size in bits (required in `cbr`, `vbr`) |
| 8, 9 | `qp_min`, `qp_max` | 10, 51 | `cbr` QP bounds; `vbr` uses `qp_max` |
| 10 | `gop` | 300 (`offline`), 0 (`low`) | Periodic IDR interval; 0 = none |
| 11 | `intra_refresh` | 0 | Refresh sweep period (0, or 2–4096 frames); needs `gop = 0` |
| 12 | `latency` | `offline` | `offline` or `low` (only the `gop` default differs) |
| 13 | `slice_max_bytes` | 0 | 0 = one slice a picture; else a slice byte cap (64–65535) |
| 14 | `packing` | `annexb` | `annexb`, or `length` (length-prefixed with an avcC) |
| 15, 16 | `fps_num`, `fps_den` | 30, 1 | Frame rate (at most 300 Hz) |
| 17 | `matrix` | `bt709` | `bt601`, `bt709` |
| 18 | `range` | `limited` | `limited`, `full` |
| 19 | `primaries` | `bt709` | `bt709`, `bt601`, `unspecified` (VUI only) |
| 20 | `transfer` | `bt709` | `bt709`, `bt601`, `srgb`, `unspecified` (VUI only) |
| 21 | `level` | 0 (`auto`) | A level_idc of Table A-1 (10 … 62), used only if it qualifies |
| 22 | `max_payload` | 65518 | Largest `UNIT` payload (64–65518); bound to the port's `max_payload` fact |
| 23, 24 | `max_width`, `max_height` | 1920, 1080 | The largest surface the heap is sized for (not a spec parameter; it changes no byte) |

Refused at `module_new`: a value out of range, `intra_refresh > 0` with
`gop > 0`, more than 300 frames a second, and `cbr`/`vbr` parameters whose
`initial_cpb_removal_delay` would be 0 or exceed its 24-bit field.

Heap: the RGBA surface, four 4:2:0 picture slots, the access-unit and slice
buffers and the per-MB state, about 29 MiB at 1920×1080 (arena 36 MiB).

Wiring into `codec` (`video_in`, whose `max_payload` is 4096) needs
`max_payload: 4096`; `mux` takes any fragment size.

## Verification

`tests/harness/tests/h264_enc.rs` holds the core to every r02 vector: the
31 stream vectors byte for byte (record stream, Appendix A hex, units, level,
QPs, MB and partition counts, slices, HRD delays, ladder attempts, caps,
`vbr` offsets, sweep starts, reconstruction SHA-256) and every §18 unit
vector, including the §18.12 decision traces. `encode_h264_module.rs` runs
every vector through the module under varied read, drain and band sizes and
tests control gating, refusals, damage frames and geometry changes.
`encode_h264_decode.rs` decodes every vector and extra streams (noise at
QPs 0–51, odd sizes, slices, refresh, `thorough`, `cbr`, `vbr`) with
Spectra's `codec` and with ffmpeg, both equal to the reconstruction byte for
byte, and runs the §16.2 refresh join tests through ffmpeg.

## Provenance (rfc_encode §3.3)

| Part | Source | Licence / lineage |
| --- | --- | --- |
| Decision layer (colour conversion, mode and partition decision, motion search, quantisation, elimination, legalisation, slicing, levels and caps, rate control, HRD, refresh, parameter-set and SEI content) | Released spec r02 (clean room: Team A, gatekeeper, Team B) | Spectra, Apache-2.0 |
| Bitstream syntax, prediction, vector prediction, scaling and inverse transform, deblocking | Written by Team B from ITU-T H.264 clauses | Spectra, Apache-2.0 |
| CAVLC codeword tables | Inverted mechanically from the in-tree h264bsd decoder port's decoding tables (`modules/app/codec/video/h264/cavlc.rs`) | h264bsd (Android/On2), Apache-2.0 |
| Deblocking α/β/tC0 and coded_block_pattern tables | Copied from the h264bsd port | h264bsd, Apache-2.0 |
| This wrapper | Team B | Spectra, Apache-2.0 |

No H.264 encoder's source was read. Reconstruction is verified against the
h264bsd port (through `codec`) and ffmpeg as black-box decoders.
