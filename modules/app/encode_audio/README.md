# `encode_audio` — audio encoder (WAV, AAC, MP3, FLAC)

`AudioSample` records in, an audio file out. The first codec is WAV
(`codec = wav`), produced under the `simple_formats` clean room
(`.context/clean_room/simple_formats/`, released specification r01, cited as
`[spec r01 §x]` throughout the core).

The output is a pure function of the parameters and the input content
[spec r01 §1.3]: the audio frames and rate records, in order. It never
depends on how frames were split into records or reads, on step slicing, or
on how fast the consumer drains. The same input gives the same bytes on
bcm2712, wasm and linux.

The format work is not here. It lives in one core, `#[path]`-mounted from
`modules/common` so every consumer compiles the same bytes:

| Core | Owns |
| --- | --- |
| `wav_enc` | The WAV writer: rate handling, downmix, `fmt ` variants, the three length policies, RF64, padding, status codes |
| `mp3_enc` | The MPEG-1/2/2.5 Layer III encoder (`codec = mp3`), integer only: polyphase analysis, MDCT, block switching, psychoacoustic model, M/S decision, CBR/VBR/ABR allocation, rate loops, Huffman coding, bit reservoir, Info/Xing frame |
| `flac_enc` | The FLAC encoder (`codec = flac`), integer only: stereo assignment, constant/verbatim/fixed/LPC subframes, wasted bits, Levinson–Durbin in Q20, exact Rice search with escapes, STREAMINFO with MD5, hold and spill |
| `aac_enc` | The AAC-LC encoder (`codec = aac`): block switching, MDCT, psychoacoustic model, M/S, quantiser, rate loop, sectioning, reservoir, raw data blocks, ADTS and AudioSpecificConfig |

This module is the fluxor wrapper. It reads `pcm` record by record
(`abi::contracts::audio_sample`): a format record is the spec's rate record
and goes to the writer in band; sample-record bytes go to the writer in any
split, and a read never runs past the end of its record into a format record.
It drains the writer's bytes to `file` under backpressure, never offering a
write larger than the ring takes.

Builds for bcm2712, wasm and linux.

## Ports

| Port | Direction | Content | Carries |
| --- | --- | --- | --- |
| `pcm` | in (0) | `AudioSample` | Interleaved s16 stereo frames, with format records stating the sample rate |
| `file` | out (0) | `OctetStream` | The WAV (or RF64) file, the ADTS file for `codec = aac`, the `.mp3` file for `codec = mp3`, or the `.flac` stream for `codec = flac`. The module finishes once it is complete and drained |
| `encoded` | out (1), optional | `AudioEncoded` | `codec = aac` and `codec = mp3`: the encoded-media record stream (below). `codec = flac` refuses it while wired (no FLAC codec byte in fluxor yet) |

## Parameters [spec r01 §2.1]

| Id | Name | Default | Meaning |
| --- | --- | --- | --- |
| 1 | `codec` | `wav` | The format: `wav` (0), `aac` (1), `mp3` (2) or `flac` (3), see below |
| 2 | `channels` | 2 | 1 or 2. 1 writes the floor mean `(L + R) >> 1` |
| 3 | `sample_rate` | 48000 | 1–768000: the file rate when no rate record precedes the first frame |
| 4 | `sample_format` | `s16` | `s16` only; other values are reserved |
| 5 | `header` | `pcm` | `pcm` (`WAVE_FORMAT_PCM`) or `extensible` (`WAVE_FORMAT_EXTENSIBLE`) |
| 6 | `length` | `stream` | `stream` writes unknown sizes; `hold` buffers up to `hold_bytes` and writes exact sizes; `declared` writes exactly `frames` frames |
| 7 | `hold_bytes` | 4194304 | 0–1073741824: the hold buffer (`hold` only). Past it, the file spills to the `stream` form |
| 8 | `frames` | 0 | The frame count for `declared`: extra frames are dropped, missing ones padded with silence |
| 9 | `rate_change` | `stop` | A rate record that changes the rate after the first frame: `stop` ends the file there; `keep` ignores it |
| 10 | `large` | `rf64` | A `declared` file too large for RIFF: `rf64` writes RF64; `error` refuses construction |

A value outside its domain, or `declared` with `large = error` and a size
RIFF cannot hold, refuses construction (`E_PARAM`) and writes nothing. So
does a heap too small for `hold_bytes`.

## `codec = aac` [aac_enc spec r03]

AAC-LC from the `aac_enc` clean room (`.context/clean_room/aac_enc/`,
released specification r03). The wrapper is `aac.rs`; the core is
`modules/common/aac_enc.rs`. Rates 8, 11.025, 12, 16, 22.05, 24, 32, 44.1
and 48 kHz (another refuses the stream with `E_RATE_RANGE` and writes
nothing); one channel (the floor mean of `L` and `R`) or two (a CPE with
per-band M/S); long, start, stop and eight-short blocks; sine windows; no
TNS or PNS. `channels`, `sample_rate`, `sample_format` and `rate_change`
keep their meaning; parameters 5–8 and 10 are ignored.

| Id | Name | Default | Meaning |
| --- | --- | --- | --- |
| 11 | `bitrate` | 0 | CBR target in bit/s, all channels, raw access-unit bits (ADTS headers are extra): 0 = `C · min(64000, 6·fs)`, else `8000·C` to `288000·C` (outside it, `E_PARAM` at construction). A non-zero value also narrows the AAC rate set to the rates with `bitrate <= 6·fs·C`: checked once `fs` is fixed, `E_RATE_RANGE`, nothing written |
| 12 | `rate_control` | `cbr` | `cbr` (0): bit reservoir and fill, exact long-run rate, never above the target from the first frame, every raw data block at most `768·C` bytes, also just below the `6·fs·C` ceiling; `vbr` (1): fixed quality, no reservoir |
| 13 | `quality` | 3 | VBR level 1–5 (higher is better); ignored for CBR |
| 14 | `packing` | `raw` | The `encoded` stream's packing: `raw` (0, with the 2-byte AudioSpecificConfig in `STREAM`) or `adts` (1, framed). `file` is always ADTS |
| 15 | `cutoff` | 0 | Band limit in Hz: 0 = automatic from the bitrate (or quality), else 1000–24000, capped at `fs/2` |

Outputs: `file` is the ADTS file, one 7-byte header (no CRC) and raw data
block per 1024-sample frame. `encoded`, when wired, is `STREAM` (codec AAC,
clock rate `fs`) once the rate is fixed, one `UNIT` per frame (KEY, never
fragmented, `pts = 1024 (t − 1)`: the first unit at −1024 carries the 1024
samples of encoder priming, which `mux` trims), then `END`. The last frame
carries up to 1023 samples of trailing zero padding. Unwired, `encoded`
gets nothing and the file is unchanged.

The input model is the shared one of `simple_formats` r02 (spec r03 §2.7):
a frame takes its place at its fourth byte, the latest rate record before
the first frame sets `fs` and only `fs` meets the AAC rate set (the nine
rates, narrowed by a non-zero `bitrate`), a record outside 1–768000 before
the first frame is `E_RATE_RANGE` at once, and 1–3 trailing bytes are
discarded with `E_PARTIAL_FRAME`. `E_PARAM` is raised only at construction.

**Bounded steps** (spec r03 §14.4). A frame's work is divided into the
spec's resumable items (segment energies, one FFT pass, one short window,
128 lines of the model, 32 lines of quantisation, one sectioning column,
one slot of spectral data, …), each with a bound in Cortex-M33
instructions, the largest 50 000. A step runs items while their bounds sum
to at most 150 000 (about 1.3 ms at 150 MHz), and at least one; ingesting up
to 4 KiB of a record counts as one item (a larger record is several). Both outputs drain from the encoder's one
output frame. The bytes never depend on where steps end, on record sizes
or on drain rates (the V37 matrix in `tests/aac_enc.rs`).

**Sizes.** The encoder state is 56 880 B on a 32-bit target (input ring,
spectra, FFT array, slot and sectioning arrays, the reuse caches, one
output frame). The quantiser table is either the full 128 KiB table, on
the heap and built in `module_new` (hosts, wasm, bcm2712), or the compact
one, 4 KiB of constants with an exact cube test above `q = 256` (32-bit
microcontrollers, `target_arch = "arm"`); both give the same bytes. The
`aac` variant for thumbv8m: heap 56 KiB, module state 4 224 B, `.text`
38 928 B, `.rodata` 19 816 B (`.text` and `.rodata` as measured for r02;
r03 adds one comparison and one field).

## Variants and sizing

The features `wav`, `aac`, `mp3` and `flac` each compile one codec in, and the
manifest declares a variant per codec plus the full build:

| Variant | Fmod | Codecs | Heap base | Ports |
| --- | --- | --- | --- | --- |
| `full` (default) | `encode_audio.fmod` | WAV, AAC, MP3, FLAC | 184 KiB (thumbv8m: 152 KiB) | all |
| `wav` | `encode_audio-wav.fmod` | WAV | 256 B | no `encoded` |
| `aac` | `encode_audio-aac.fmod` | AAC | 184 KiB (thumbv8m: 56 KiB) | all |
| `mp3` | `encode_audio-mp3.fmod` | MP3 | 48 KiB | all |
| `flac` | `encode_audio-flac.fmod` | FLAC | 152 KiB | no `encoded` |

A build carries only its codecs' code and state. Every variant accepts the
same parameters, so a graph moves between variants unchanged; a `codec`
the build does not carry fails construction with `E_PARAM` ("this variant
does not carry the codec"). Select one with `variant: aac` on the module
entry.

An instance's heap is the variant's base plus `hold_bytes`
(`[capacities] heap_per_param`). The base is the largest per-codec budget
in the build (`WAV_HEAP`, `AAC_HEAP`, `MP3_HEAP`, `FLAC_HEAP` in `mod.rs`), one figure on
every ABI except AAC's, which is smaller on a 32-bit microcontroller (the
compact quantiser table needs no heap; the manifest states it per target);
a compile-time assertion holds each budget at least what its
codec allocates, and `tests/encode_audio_variants.rs` holds the manifest to
the budgets. `hold_bytes` defaults to 4 MiB on hosts and wasm and to 0 on a
32-bit microcontroller, where a held header is something a graph asks for.
The port rings shrink there too (`thumbv8m` entries in the manifest).

rp2350 is not yet in `hardware_targets`. Every codec now links there (MP3
since r02 is integer only: no floating point, no 64-bit division by a variable,
checked by `tools/ci/pic_link_check.sh` and a `thumbv8m` build of the `mp3`
variant), and the `aac`, `mp3` and `flac` variants are sized for it. It joins once
each codec's worst unit of work is measured on rp2350 against the 2 ms step
deadline (mp3_enc r05 release condition 1, carried since r01; spec r05 §14.2 estimates the
largest MP3 unit, 59 504 operations, at 0.6–1.2 ms at 150 MHz; flac_enc r01
release condition C-4, spec r01 §12.2 estimates the largest FLAC unit at
about 1.1 ms there).

## `codec = mp3` [mp3_enc spec r05]

MPEG-1, MPEG-2 (LSF) and MPEG-2.5 Audio Layer III from the `mp3_enc` clean
room (`.context/clean_room/mp3_enc/`, released specification r05; r03 to
r05 changed no byte of r02, only the status order, the rate checks and
their codes), in integer arithmetic throughout: the same bytes on every
target (the r02 vectors were checked on aarch64, x86_64 and wasm32; r05's
82 rows repeat their bytes or refuse). The encoder string in
the Info/Xing frame is `Spectra01` (D-41). The wrapper is `mp3.rs`; the core
is `modules/common/mp3_enc.rs`.

- **Rates** (no resampler): 32, 44.1, 48 kHz (MPEG-1, 1152-sample frames);
  16, 22.05, 24 kHz (MPEG-2 LSF, 576-sample frames); 8, 11.025, 12 kHz
  (MPEG-2.5). The rate check is the one every codec of this module makes
  (spec r05 §2.2, D-71): before the first frame a format record is checked
  on arrival only against 1–768000 (outside: `E_RATE_RANGE` at once,
  nothing written); `sample_rate` has the same domain. The stream rate
  `fs` (the last record before the first frame, else `sample_rate`) is
  checked once, when the first frame arrives or the input ends, against
  the MP3 rate set (the nine rates, narrowed for CBR and ABR to those whose
  family holds `mp3_bitrate`): outside it is `E_RATE_RANGE`, nothing
  written. `E_PARAM` is raised only at construction. So a provisional rate
  replaced before the first frame encodes (`96000` then `44100` encodes at
  44.1 kHz).
- Memory the host cannot provide (the encoder, or a `hold_bytes` hold
  buffer of up to 1 GiB) refuses the start with the host's out-of-memory
  status, not `E_PARAM`; the module never starts with less (spec r05 §2.4,
  D-74).
- One coded channel (the floor mean) or two, as L/R stereo or joint stereo
  with M/S chosen per frame; long, start, short and stop blocks; the bit
  reservoir; optional CRC.
- **Rate control**: CBR at every bitrate of the family; VBR (`vbr_quality`
  0 best … 9: each frame takes the smallest bitrate holding what the model
  asks for, about 200 kb/s at 0 and 100 kb/s at 4 on music at 44.1 kHz);
  ABR (a controller steers variable frames to average `mp3_bitrate`).
- Input: audio bytes form one sequence across records (a frame takes its
  place at its fourth byte, so frames may be split across records and
  around a format record); 1–3 bytes left at the end of input, or at a
  `stop` rate change, are dropped with `E_PARTIAL_FRAME`. A 6-byte record
  is a format record by its length; one without the magic is discarded
  (logged once, no status code, pending bytes stay pending; spec r05 §2.9).
- Status codes (spec r05 §2.8) are logged once each in a fixed order that
  no step timing changes: `E_RATE_CHANGE`, `E_PARTIAL_FRAME`,
  `E_HOLD_SPILL` (logged once the input has ended, though the spill writes
  its bytes when it happens), then a terminal code, which is the last.

`channels`, `sample_rate`, `sample_format`, `hold_bytes` and `rate_change`
keep their meaning; 5, 6, 8 and 10 are ignored.

| Id | Name | Default | Meaning |
| --- | --- | --- | --- |
| 21 | `mp3_bitrate` | 128 | kb/s: the CBR bitrate or the ABR target. MPEG-1: 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320; MPEG-2/2.5: 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160. Ignored for VBR (any value of either list) |
| 22 | `stereo` | `joint` | `joint` (0): M/S per frame; `lr` (1): plain stereo. Two channels only |
| 23 | `crc` | `off` | `on` (1) protects every audio frame with the Layer III CRC-16 |
| 24 | `info` | `hold` | The Info (CBR) or Xing (VBR, ABR) frame: `hold` (0) holds `file` until the end to write the full form (frame count, bytes, seek table, gapless delay 528 and padding), spilling to the streaming form past `hold_bytes` (`E_HOLD_SPILL`); with `hold_bytes = 0` it writes the streaming form first, no error; `stream` (1) writes the streaming form first; `none` (2) writes none |
| 25 | `reservoir` | `on` | `off` (0) sets `main_data_begin = 0` in every frame |
| 26 | `mp3_rate_control` | `cbr` | `cbr` (0), `vbr` (1) or `abr` (2). Prefixed because `rate_control` is AAC's tag 12 (spec r05 D-68) |
| 27 | `vbr_quality` | 4 | 0 (best) … 9, VBR only |

Outputs: `file` is the bare `.mp3` stream (no ID3): the Info or Xing frame,
then every audio frame. `encoded`, when wired, is `STREAM` (codec MP3,
framed, clock rate `fs`, no config), one `UNIT` per audio frame (KEY, never
fragmented, `pts = spf·k − 1057` with `spf` 1152 or 576: the 1057 samples
of delay are priming the muxers trim), then `END`. `file`'s audio frames are
the units' payloads. `ffmpeg` does not apply the gapless fields for this
encoder string (spec r05 §13.6), so it plays 1057 samples late with the tail
padding; the `encoded` path through `mux` trims the start exactly (Matroska
takes all nine rates; MP4 refuses MPEG-2.5).

A step runs at most one unit of the core's work (spec r05 §14.1: a frame's
block types, half a granule-channel's analysis, the frame's model, a
granule-channel's set-up, one rate-loop probe or noise evaluation, one
frame's assembly, or a 256-frame slice of the Xing seek table), the largest
59 504 operations; the bytes never depend on how units fall into steps. The
encoder (48 152 bytes on a 32-bit target, 48 208 on a 64-bit one) and, for
`info = hold`, the hold buffer are allocated from the arena in
`module_new`. On one Pi 5 core (release build) 44.1 kHz stereo at
128 kb/s CBR encodes at about 0.035 of real time, 16 and 22.05 kHz mono
at under 0.01.

## `codec = flac` [flac_enc spec r01]

FLAC from the `flac_enc` clean room (`.context/clean_room/flac_enc/`,
released specification r01, cited there as `[spec r01 §x]` over RFC 9639).
The wrapper is `flac.rs`; the core is `modules/common/flac_enc.rs` (with
`flac_enc/bits.rs`, `lpc.rs`, `md5.rs`, `rice.rs`), integer only, with no
64-bit division. The module writes 16-bit mono or stereo (`channels`; mono
is the floor mean) at any rate of the FLAC rate set: 1–65535 Hz and every
multiple of 10 Hz up to 655350 Hz. Other rates are refused with
`E_RATE_RANGE` once `fs` is fixed, and nothing is written. The core also
takes 1–8 channels of 8-, 12-, 16-, 20- or 24-bit samples, which the core
vectors use. Every stream is in RFC 9639's streamable subset: fixed block
size, constant, verbatim, fixed (orders 0–4) and LPC (orders up to 12)
subframes, wasted bits, the four stereo assignments costed exactly,
partitioned Rice coding (escaped partitions at level 2 only). `channels`,
`sample_rate`, `sample_format`, `hold_bytes` and `rate_change` keep their
meaning; parameters 5, 6, 8 and 10 are ignored.

| Id | Name | Default | Meaning |
| --- | --- | --- | --- |
| 31 | `flac_level` | 1 | 0 fast (block 1152, fixed predictors, partition order ≤ 4), 1 default (block 4096, LPC orders 4 and 8, ≤ 6), 2 best (block 4096, LPC orders 1–12, ≤ 8, escapes) |
| 32 | `flac_streaminfo` | `hold` | `hold` (0): hold the output up to `hold_bytes` so STREAMINFO carries the frame sizes, the sample total and the MD5. `stream` (1): write STREAMINFO at once with those fields "unknown" (0) |
| 33 | `flac_block_size` | 0 | 0 takes the level's block; else 192, 256, 512, 576, 1024, 1152, 2048, 2304, 4096 or 4608 |
| 34 | `flac_padding` | 0 | 0–65536 bytes of PADDING block after the Vorbis comment; 0 writes none |

`file` is `fLaC`, STREAMINFO, a VORBIS_COMMENT holding only the vendor
string `Spectra01`, an optional PADDING block, then the frames (63 bytes of
metadata without padding). With `hold`, nothing is written until the input
ends: if the whole file fits `hold_bytes` it is written with the exact
STREAMINFO, otherwise the output spills as soon as it outgrows the
buffer. A spill writes STREAMINFO in the stream form and logs `E_HOLD_SPILL`
once the input has ended. `hold_bytes = 0` is the stream form,
deliberately, and logs nothing. There is no SEEKTABLE.

`encoded` stays unwired: fluxor has no FLAC codec byte yet
(`.context/clean_room/flac_enc/questions.md` F-1). A graph that wires it
with `codec = flac` is refused at construction with `E_PARAM`: "flac: the
encoded output needs a FLAC codec id in fluxor (F-1); use the file output".
The record-stream form is specified (spec r01 §14) for when the byte
exists. The input model and status codes are the shared ones (as for
`mp3`): `E_RATE_CHANGE`, `E_PARTIAL_FRAME`, `E_HOLD_SPILL` in that order,
`E_PARAM` and `E_RATE_RANGE` terminal.

**Bounded steps** (spec r01 §12). The core advances by the spec's units:
up to 256 sample frames of intake, one signal's set-up, its windowing, four
lags of autocorrelation (the last also runs the recursion), 2048 positions
of one candidate's residual, 1024 residuals of its Rice table, its order
choice, the stereo assignment and frame header, 1024 samples of writing,
the frame close, 16 KiB of hold copy. A step runs one unit and otherwise
moves bytes. On one Pi 5 core (release build), the longest unit at the
module's largest configuration (stereo, level 2, block 4608) takes about
23 µs, and the core's largest (8 channels, 24-bit) about 50 µs.

**Sizes** (spec r01 §13). The encoder state (about 5 KiB) and its buffers
are allocated from the arena in `module_new`, sized by the parameters:
about 148 KiB at the largest module configuration (stereo, level 2, block
4608), about 30 KiB at level 0 (block 1152). The hold buffer comes on top.

## End of input and errors [spec r01 §2.9, §2.10]

- **End of input** is the `pcm` producer hanging up, seen only when a read
  then finds the input empty and nothing is staged. The writer then finishes
  the file (the header for `hold`, padding for `declared`), and the module
  finishes once it is drained. Every file that has begun is completed.
- **Non-terminal errors** are logged once each and the file continues as the
  specification says: `E_RATE_CHANGE`, `E_HOLD_SPILL`, `E_EXTRA`, `E_SHORT`,
  `E_PARTIAL_FRAME`.
- **Terminal errors** are logged once: `E_PARAM` (at construction) and
  `E_RATE_RANGE` (a rate record outside 1–768000 before the first frame).
  Neither leaves any output; after `E_RATE_RANGE` the module discards input
  until its producer hangs up.
- A 6-byte record that is not a format record is outside the input model: it
  is dropped and logged once.

## Memory [spec r01 §2.11]

The state holds 4 KiB of input staging, 4 KiB of output staging and the
writer (header assembly, a partial frame). The hold buffer, `hold_bytes`, is
allocated once in `module_new`, only for `length = hold`. The declared arena
is 8 MiB, which holds the default 4 MiB.

## Tests

- `tests/harness/tests/aac_enc.rs` holds the AAC core to all 42 test
  vectors of aac_enc spec r03 §16.2 (ADTS and record-stream SHA-256) under
  several input splits, step slicings, both quantiser tables and with and
  without each acceleration, the §16.6 resumable-step matrix on V37, the
  §16.3 equivalence vectors, the §16.4 spot checks, the §16.5 unit vectors
  U1–U5, the reservoir traces of V38–V42, the §2.7 input model with the
  §16.8 status vectors S1–S7, and a sweep holding `0 <= V <= Vtop` and
  every frame within `6144·C` bits on all nine rates up to the bitrate
  ceiling; `encode_audio_aac.rs` drives `codec = aac` through this module
  (V37's output side: `encoded` wired or not, drained a byte a step; S1–S7
  with the statuses logged); `aac_enc_quality.rs` decodes every vector with
  ffmpeg and Spectra's decoder, holds the §17.3 and §17.5 quality floors,
  and decodes coded signals just below the ceiling (a regression fixture
  of Team B's output, not a spec vector).

- `tests/harness/tests/mp3_enc.rs` holds the MP3 core to the 81 core
  vectors of mp3_enc spec r05 §15.3 (all but the module-only V50; file and
  record SHA-256 and status lists), each with its own delivery (record
  splits down to one byte, inserted format records, tails, unit stepping),
  the rows that list them under both schedules E and L, and again under
  other splits and slicings, the §15.4 unit vectors and power checks, the
  Appendix A and §11.1 table hashes, the units per frame of §14.3, the
  input model and rate checks, the Info/Xing fields and the early spill.
  `mp3_enc_decode.rs` decodes every distinct vector output with ffmpeg
  (CRC and bitstream checks) and the MPEG-1 ones with Spectra's decoder,
  holds the §16.5 quality floors and reports the real-time factor;
  `encode_audio_mp3.rs` drives all 82 vectors through this module with
  their own deliveries (malformed 6-byte records included) and the
  schedule rows under E and L, reading the status list from the log, and
  the memory refusal.

- `tests/harness/tests/flac_enc.rs` holds the FLAC core to all 37 stream
  vectors of flac_enc spec r01 §15.2 (SHA-256) whole and under four step
  slicings, decodes each with Spectra's `flac_dec` and with ffmpeg as a
  black box (the samples exactly, STREAMINFO and its MD5 checked), runs
  the 14 module vectors of §15.3 through the core's input model under four
  record splittings, checks every §15.4 unit vector (CRCs, coded numbers,
  rate forms, MD5 messages, windows, the LPC trace, the Rice choice, the
  channel assignment and V19 in full), the construction refusals, the §13
  sizes and the longest unit. `encode_audio_flac.rs` drives M01–M14
  through this module with their status lists read from the log, under
  several splittings, rings and drain rates, plus malformed records, the
  wired-`encoded` refusal and the memory refusal.

- `tests/harness/tests/wav_enc.rs` holds the core to every WAV known-answer
  vector in spec r01 §8.1, byte for byte (full hex or SHA-256), and to the
  rules behind them under many input and output splits.
- `encode_audio_module.rs` drives this module end to end: the vectors from
  `AudioSample` records with format records, arbitrary record sizes and drain
  rates giving identical bytes, a 16-byte output ring, input queued before
  the hang-up, logged status codes, and the `E_PARAM` refusals.
