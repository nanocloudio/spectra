# `encode_hevc` — HEVC Main encoder (IDR, low-delay P, intra refresh)

**Not published:** the manifest's `[publish] withheld` keeps this module out
of published bundles; it builds and runs in-tree.

`VideoRaster` frames in, H.265 out as the fluxor encoded-media record stream
(`abi::contracts::encoded`: `STREAM`, `UNIT`, `END`). Produced under the
`hevc_enc` clean room (`.context/clean_room/hevc_enc/`, released
specification r03, cited as `[spec r03 §x.y]`; r03 supersedes r02 and
r01). The encoder is the shared core `modules/common/hevc_enc.rs` (with
its files under `modules/common/hevc_enc/`); this module is the fluxor
wrapper: raster
assembly (`modules/common/raster_surface.rs`), control records, record
framing and backpressure.

The output is a pure function of the parameters, the assembled frames and
the control records with their positions [spec r03 §13]. It never depends on
how frames were split into regions or reads, on step slicing (each step runs
a bounded amount of core work and the decisions suspend between
CU codings, [spec r03 §14.2]) or on how fast the consumer drains, and it is
the same on bcm2712, wasm and linux.

What it writes: Main profile, Main tier, 8-bit 4:2:0, progressive frames.
A stream's first picture, a picture a force-key record names and every
`gop`-th picture are IDR pictures (`IDR_N_LP`, VPS/SPS/PPS in band); the
others are P pictures (`TRAIL_R`) predicted from the previous decoded
picture, low delay. `gop: 1` makes every picture IDR, which is r01's
all-intra stream byte for byte. CTB 32×32, coding blocks 32 to 8 with intra
N×N at 8×8, transform blocks 32 to 4; inter CUs 2N×2N only: skip, merge
(five candidates) or AMVP with a motion search (hexagon then diamond in
`balanced`, diamond in `fast`, half- and quarter-sample refinement), intra
CUs in P pictures, and a static-CTU rule (a CTU whose source equals the
previous source is skipped). Strong intra smoothing, deblocking and SAO
(edge and band, decided per CTB). Presets `fast` and `balanced`. Rate
control `cqp` (`qp_i`, `qp_p`), `cbr` with an HRD the stream is guaranteed
to satisfy (`cbr_flag = 0`, a buffering period and picture timing SEI in
every access unit), or `vbr`: constant `qp_i`/`qp_p` under the same peak-rate
HRD, raising QP only while the buffer runs low. Every access unit is held to
its level's MinCr cap by a re-coding ladder (`q`, `q + 6`, 51, then a fixed
emergency form). The level is chosen automatically (or checked, when
explicit) against Annex A.

**Intra refresh** (`intra_refresh: P`, with `gop: 0`, typically with
`latency: low`) replaces periodic IDR pictures by a wave of intra CTB
columns that sweeps the picture every `P` frames or fewer [spec r03 §11.1].
Every sweep start carries VPS/SPS/PPS and a recovery point SEI; inter
prediction in the refreshed (clean) region is limited so that it never
reads the not-yet-refreshed region, even through the interpolation filters
and the loop filters' reach, and intra blocks on the band's right edge avoid
the samples above-right of them. A decoder that starts at any sweep start,
with any content or none in its reference, outputs exactly this encoder's
pictures from the recovery point (the end of that sweep) on.

**Slices** (`slice_max_bytes: M`, 64–65535) cut each picture into
independent slice segments of at most `M` bytes each (before emulation
prevention and framing), CTU by CTU, up to the level's slice limit, whose
last slice takes the rest [spec r03 §6.2]. SAO is off in that mode and the
loop filters cross slice boundaries. Not in r03: B pictures, TMVP, SAO with
slices, Main 10.

Builds for bcm2712, wasm and linux. No rp2350 build: two 4:2:0 pictures,
16-bit levels and an RGBA surface do not fit an MCU, and no MCU workload
names a video encoder (rfc_encode E4 target rule; backlog S5.10b).

## Ports

| Port | Direction | Content | Carries |
| --- | --- | --- | --- |
| `pixels` | in (0) | `VideoRaster` | Frames as bands or damage regions, RGB565 or RGBA8; `width`/`height` bound to `max_width`/`max_height` |
| `control` | in (1), optional | `OctetStream` | Positioned control records (interim wire form below) |
| `encoded` | out (0) | `VideoEncoded` | codec `h265`, packing `annexb` or `length_prefixed` (hvcC), 90 kHz clock, one unit per frame (`KEY` on IDR pictures) fragmented at NAL boundaries to `max_payload` |

The input ends (and the module finishes, after `END`) when a read finds
nothing, the producer has hung up and nothing is buffered. Input that ends
before any frame writes nothing: there is no `STREAM` to end.

A surface outside 2–8192 pixels, larger than `max_width` × `max_height`, or
for which no level qualifies is refused frame by frame (a fault is logged,
nothing is written, the stream goes on and the clock steps as for a coded
frame) [spec r03 §2.1]. A refused frame changes no other stream state
(the reference, `cbr` state and IDR counter are untouched; the next coded
frame continues the stream), and of the records applying at it a set
bitrate takes effect, a force key is carried to the next coded frame and a
set frame rate is held over a geometry refusal [spec r03 §11, D-63]. A
damage frame with no retained surface of its geometry is discarded the same
way [spec r03 §3.1]. The access-unit buffer is sized per stream [spec r03
§14.1]: allocated at `module_new` for the largest surface at the configured
frame rate, and grown at a stream's first frame when a lower frame rate
raises the cap; if the heap cannot grow it, that frame is refused as a
fault.

### Control records

The specification fixes what the records mean [spec r03 §11]; their wire
form is to be fluxor's `EncodeControl` contract (rfc_encode F6), which does
not exist yet. Until it does, `control` takes the interim 16-byte
little-endian record `encode_h264` takes:

| Bytes | Field |
| --- | --- |
| 0 | kind: 1 force key (the frame is an IDR picture), 2 set bitrate, 3 set frame rate, 4 horizon |
| 1–3 | zero |
| 4–7 | `n`: the input frame index the record applies at (u32) |
| 8–11 | bitrate in bit/s, or the frame rate's numerator (u32) |
| 12–15 | the frame rate's denominator (u32) |

Frame `n` is not coded until the control stream has passed it (a record
beyond `n`, or a horizon at or beyond `n`), so the records applying to each
frame are a function of the inputs alone [spec r03 §2.1]. An unwired port,
or a control stream that has hung up, passes every frame. A late record
applies at the next frame to be coded. A set-frame-rate record that changes
the rate starts a new stream (a `STREAM` record, new parameter sets).

## Parameters [spec r03 §2.2]

| Id | Name | Default | Meaning |
| --- | --- | --- | --- |
| 1 | `preset` | `balanced` | `fast`, `balanced` [spec r03 §12] |
| 2 | `rate_control` | `cqp` | `cqp`, `cbr`, `vbr` [spec r03 §10] |
| 3 | `qp_i` | 24 | `cqp`: the QP of IDR pictures; `vbr`: their base QP |
| 4 | `bitrate` | — | `cbr` target, 1000 – 960 000 000 bit/s (required in `cbr`; unused otherwise) |
| 5 | `max_bitrate` | `cbr`: = `bitrate` | The HRD rate (≥ `bitrate` in `cbr`; required in `vbr`) |
| 6 | `buffer_size` | — | CPB size in bits (required in `cbr`, `vbr`) |
| 7, 8 | `qp_min`, `qp_max` | 10, 51 | `cbr` QP bounds; `vbr` uses `qp_max` |
| 9 | `gop` | 300 (`offline`), 0 (`low`) | IDR interval; 0 none; 1 every picture (r01's stream) |
| 10 | `intra_refresh` | 0 | 0, or the refresh sweep period 2–4096 frames; needs `gop: 0` |
| 11 | `latency` | `offline` | `offline` or `low` (only the `gop` default differs) |
| 12 | `slice_max_bytes` | 0 | 0 = one slice a picture; else the slice byte cap 64–65535 |
| 13 | `packing` | `annexb` | `annexb`, or `length` (length-prefixed with an hvcC) |
| 14, 15 | `fps_num`, `fps_den` | 30, 1 | Frame rate (at most 300 Hz) |
| 16 | `matrix` | `bt709` | `bt601`, `bt709` |
| 17 | `range` | `limited` | `limited`, `full` |
| 18 | `primaries` | `bt709` | `bt709`, `bt601`, `unspecified` (VUI only) |
| 19 | `transfer` | `bt709` | `bt709`, `bt601`, `srgb`, `unspecified` (VUI only) |
| 20 | `level` | 0 (`auto`) | A `general_level_idc` of Table 5-1 (30 … 186), used only if it qualifies |
| 21 | `max_payload` | 65518 | Largest `UNIT` payload (64–65518); bound to the port's `max_payload` fact |
| 22, 23 | `max_width`, `max_height` | 1920, 1080 | The largest surface the heap is sized for (2–8192; not a spec parameter, it changes no byte) |
| 24 | `qp_p` | 26 | `cqp`: the QP of P pictures; `vbr`: their base QP (added in r02, after r01's ids) |

Refused at `module_new`: a value out of range (`intra_refresh` 1,
`slice_max_bytes` 1–63), `intra_refresh` with a `gop` other than 0, more
than 300 frames a second, and `cbr`/`vbr` parameters whose
`initial_cpb_removal_delay` would be 0 or exceed its 24-bit field.

Heap [spec r03 §14.1]: the RGBA surface, four picture slots (source,
previous source for the static rule, reconstruction, and the decoded
picture that is the next reference; three with `gop: 1`), 16-bit levels,
per-4×4 and per-CTB state and the access unit (sized for the largest
surface's cap at the configured rate), plus a slice buffer as large as the
access unit when `slice_max_bytes` is set. At 1920×1080 that is about
28 MiB (25 MiB with `gop: 1`, 29 MiB with a slice cap); arena 34 MiB.
1280×720 needs about 13 MiB, 640×360 about 3.2 MiB.

Speed on a Raspberry Pi 5 (one core, 1920×1080, `qp_i` 24, `qp_p` 26, four
frames IDR + 3 P): textured moving content (P2) about 1.1 fps `balanced`
and 1.3 fps `fast`; a pattern panning 15 samples a picture (P4) about 1.7
and 3.0 fps. All-IDR (`gop: 1`) streams run at 0.4–1.3 fps. The encoder is
built for stills, screen capture and short clips, not live 1080p. Intra
refresh (period 10) runs at about 1.2 fps `balanced`, a 200-byte slice cap
(75 slices a picture) at 1.3 `balanced` and 2.4 `fast` on P2. Every module
step stays under 2 ms (largest measured 1.7 ms; 1.2 ms in slice mode, where
a CTU that opens a new slice is decided twice).

## Joining a refresh stream (release condition C-5)

A refresh stream has no IDR picture after its first, so a decoder that
joins it (after loss, or tuning in) must **start at a recovery point**: a
sweep-start access unit, which is a non-IRAP P picture carrying the
parameter sets and a recovery point SEI. Not every decoder does; the ones
in reach were checked:

- **ffmpeg** (libavcodec's HEVC decoder, 7.1.3, as a black box) does: from
  every sweep start of the nine r03 refresh vectors, decoded cold (nothing
  before) and spliced onto another stream, its output equals the encoder's
  reconstruction from the recovery point on (`encode_hevc_decode.rs`,
  `join_tests_from_every_sweep_start`). It logs "Could not find ref" for
  the pictures before the recovery point and outputs them with substituted
  references.
- **Spectra's own HEVC paths** do not decode HEVC streams at all: `codec`
  decodes H.264 only, `media_demux` and `mux` pass H.265 through without
  decoding, and `hevc_probe`/`hevc_decode` are BCM2712 hardware bring-up
  stages. So nothing in Spectra consumes a refresh stream by decoding it
  today.

A consumer whose decoder only starts at an IRAP picture (many hardware
decoders and players) cannot join a refresh stream mid-way: use periodic
IDR pictures (`gop`) or send a force-key control record when a receiver
joins (the next frame is an IDR picture, and the wave restarts after it).
Whether r04 should offer a periodic CRA picture for such decoders is the
spec's open question Q-11.

The hvcC's `array_completeness` is 0 because the parameter sets are also
in band (spec r03 §4.5); whether a muxer should write the `hvc1` or the
`hev1` sample entry for it is the spec's open question Q-2.

## Verification

`tests/harness/tests/hevc_enc.rs` holds the core to every r03 vector: the
55 stream vectors byte for byte (record stream, Appendix A hex, units and
`KEY`, level, picture types, QPs, ladder attempts, CU, P-CU, static-CTU,
SAO and slice counts, refresh bands, reconstruction SHA-256; V-01 … V-23 are
r01's under `gop: 1`, V-24 … V-40 r02's, unchanged with the r03 features
off), the bytes' independence of step slicing (slice mode included), and
every §17 unit vector (transforms, intra and inter prediction, merge and
AMVP lists, CABAC, both context tables, residual and inter syntax,
deblocking, SAO, parameter sets, refresh geometry, vector legality, the
recovery point SEI and slice headers). `encode_hevc_module.rs` runs the
vectors through the module under varied read, drain and band sizes and
tests control gating, force key, refusals, damage frames and parameter
domains. `encode_hevc_decode.rs` decodes every vector and 46 further
streams with ffmpeg, equal to the reconstruction byte for byte, and runs
the join tests: from every sweep start of every refresh vector, cold and
spliced, ffmpeg's output equals the reconstruction from the recovery point
on; with either refresh constraint removed (a test-only hook in the core,
never set by the module: no vector limit, or an adversarial band-edge mode)
the same tests fail. Spectra has no software HEVC decoder, so ffmpeg is the
decode oracle. `hevc_enc_timing.rs` (run by hand) measures the bounded
steps and speed.

The goldens are provisional under release condition C-1: the normative
tables were restated from memory (H.265 was not obtained), and the vectors
stand until the citations are checked against H.265 itself.

## Provenance (rfc_encode §3.3)

| Part | Source | Licence / lineage |
| --- | --- | --- |
| Decision layer (colour conversion, picture types, quadtree, intra, merge, AMVP and motion-search decisions, static CTUs, intra refresh, slicing, quantisation, SAO decision, levels and caps, rate control, HRD, parameter-set, SEI and hvcC content) | Released spec r03 (clean room: Team A, gatekeeper, Team B) | Spectra, Apache-2.0 |
| Normative layer (intra and inter prediction, merge and AMVP lists, transforms, scaling, deblocking, SAO, CABAC, residual and inter syntax) | Written by Team B from the spec's restatement of ITU-T H.265 clauses (§7, §8) | Spectra, Apache-2.0 |
| This wrapper | Team B, after `encode_h264`'s | Spectra, Apache-2.0 |

No HEVC encoder's source was read. Reconstruction is verified against
ffmpeg as a black-box decoder.
