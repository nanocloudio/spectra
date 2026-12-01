# `mux` — encoded-media record streams to a Matroska, WebM or MP4 file

Up to four fluxor encoded-media record streams (`abi::contracts::encoded`) in,
one per track, and one Matroska, WebM or MP4 file out. It is the muxer half of
remux (`rfc_encode` §4.3: `media_demux` → `mux`, no decode), and the container
stage after any encoder that emits the record stream.

The container logic is the clean-room core `modules/common/mkv_mux.rs`,
written from the released specification `mkv_mux` r02
(`.context/clean_room/mkv_mux/spec/mkv_mux_r02_released.md`, private planning
repository). MP4 is a second clean-room core, `modules/common/mp4_mux.rs`,
from `mp4_mux` r02 (see [MP4](#mp4) below). `reader.rs` parses each input
with the contract's own `parse` and `Sequence` and hands the chosen core
events; `container` picks the core, and the instance holds one of the two
(a tagged union). Every rule is the spec's; the decision numbers (D-n) are
its.

## Ports

| Port | Type | Track | Carries |
| --- | --- | --- | --- |
| `video` (in 0) | `VideoEncoded` | 1 | H.264 or H.265, length-prefixed (avcC / hvcC config) or Annex B; VP8 raw |
| `audio` (in 1) | `AudioEncoded` | 2 | AAC raw (AudioSpecificConfig) or ADTS; MP3 framed; Opus raw, with or without OpusHead; PCMU and PCMA raw |
| `video2` (in 2) | `VideoEncoded` | 3 | as `video` |
| `audio2` (in 3) | `AudioEncoded` | 4 | as `audio` |
| `file` (out 0) | `OctetStream` | — | the file's bytes, forward only |

A port's TrackNumber is its index + 1 whichever inputs deliver (D-1), so an
audio-only graph wired to `audio` writes track 2. An unwired input is not a
track. Inputs take fragments of any size, so no `max_payload` is declared.

| Codec | CodecID | CodecPrivate |
| --- | --- | --- |
| H.264 | `V_MPEG4/ISO/AVC` | the avcC, or one built from in-band SPS/PPS (Annex B input, converted to 4-byte lengths) |
| H.265 | `V_MPEGH/ISO/HEVC` | the hvcC, or one built from in-band VPS/SPS/PPS |
| VP8 | `V_VP8` | none |
| AAC | `A_AAC` | the AudioSpecificConfig, or the 2 bytes built from the first ADTS header (headers stripped) |
| MP3 | `A_MPEG/L3` | none |
| Opus | `A_OPUS` | the OpusHead, or a family-0 one built from the record (≤ 2 channels); `CodecDelay` and `SeekPreRoll` always |
| PCMU, PCMA | `A_MS/ACM` | an 18-byte WAVEFORMATEX, format tag 7 or 6 |

Picture size, sample rate and channel count are read from the bitstream (SPS,
VP8 key frame, AudioSpecificConfig, ADTS or MP3 header, OpusHead), never
guessed (D-13): a unit that cannot supply a fact the track still lacks is
dropped and the track waits for one that can.

## Parameters

| Tag | Name | Default | Range | Meaning |
| --- | --- | --- | --- | --- |
| 1 | `container` | `matroska` | `matroska`, `webm`, `mp4`, `mp4_fragmented` | DocType. `webm` muxes VP8 and Opus only; any other codec refuses the whole file, which is then empty (D-28). The MP4 values select the MP4 core ([MP4](#mp4)) |
| 2 | `cluster_ms` | 5000 | 1–32767 | a cluster closes before a block this many ms after its start |
| 3 | `cluster_bytes` | 2097152 | 64–268435455 | most data bytes in a cluster; at least `max_unit_bytes` × 1.25 + 32 |
| 4 | `max_unit_bytes` | 1048576 | 16–16777216 | largest access unit; a larger one is skipped and dropped |
| 5 | `queue_bytes` | 4194304 | `max_unit_bytes` + 64 – 268435455 | per-input queue; a full queue stops reading that input. Never changes the output |
| 6 | `cues` | `on` | `on`, `off` | write the Cues index after the last cluster |
| 7 | `cues_max` | 4096 | 2–65536 | most cue points; past it every other one is dropped and the stride doubles |
| 8 | `language` | `und` | one ISO 639-2 code, or up to 15 comma-separated in port order | Language of every track, or of each port (`eng,fre`: track 1 `eng`, track 2 `fre`, the rest `und`) |
| 9 | `colour_matrix` | unset (255) | 0, 1, 2, 4–14 | MatrixCoefficients of every video track |
| 10 | `colour_range` | unset (255) | 0–3 | Range |
| 11 | `colour_transfer` | unset (255) | 1, 2, 4–18 | TransferCharacteristics |
| 12 | `colour_primaries` | unset (255) | 1, 2, 4–12, 22 | Primaries |
| 13 | `uid_seed` | unset | a decimal unsigned 64-bit number | SegmentUUID and TrackUIDs from a splitmix64 of the seed; unset: no SegmentUUID and TrackUID = TrackNumber |

A value outside its range, or a combination that breaks the `cluster_bytes`
bound, fails `module_new` (`E_PARAM`) and nothing is written. The instance
needs `inputs × (queue_bytes + 64 KiB) + cluster_bytes + cues_max × 24` bytes
of heap, about 10.3 MiB at the defaults with two inputs; the arena is 20 MiB,
enough for all four at the defaults.

## How it works

- **Layout.** EBML header, then a Segment of unknown size: a SeekHead (Info
  and Tracks), Info (TimestampScale 1 ms, no Duration, no date), Tracks, the
  clusters, then the Cues. Nothing is ever patched, so the output can go to a
  pipe.
- **Header** is written once every wired input has stored its first unit or
  ended, so it describes each track from its own records. An input that sends
  nothing holds the file back until it ends; one that ends without a unit is
  left out. If no input stores a unit, the output is empty.
- **Interleave.** Units go out in decode-time order (milliseconds), ties to
  the lower port, each once every live track has a unit waiting. A track that
  has ended no longer holds the others.
- **Blocks.** One `SimpleBlock` per unit, no lacing, keyframe flag from `KEY`.
  Block times are presentation times rounded to the nearest millisecond
  (halves up) from each unit's own `pts`, so nothing drifts. Opus times add
  the OpusHead pre-skip back (Matroska subtracts `CodecDelay`). A time before
  −32.768 s is dropped; negative times down to that are written relative to a
  cluster at 0 (decode, do not present). A unit presented before it is
  decoded (after rounding), or more than 32.768 s after, is dropped, which is
  what guarantees every block fits its cluster.
- **Clusters** are buffered whole and written with their exact size. A new
  one starts at each keyframe of the lowest-port (lead) video track, at
  `cluster_ms`, at `cluster_bytes`, or when the 16-bit block offset would
  overflow. Its timestamp is the later of its first block's time and the
  previous cluster's, so cluster timestamps never decrease (a keyframe
  presented earlier gets a negative offset instead).
- **Cues** list the lead video track's keyframes, or the first block of each
  cluster when there is no video, with the cluster and block positions. Each
  cue point's time is later than the one before, so the Cues are sorted
  without a sort.
- **Drops.** A `TRUNCATED` unit, one over `max_unit_bytes`, one out of decode
  order, an empty one (any codec), or one whose bitstream yields no frame is
  dropped. So is an Annex B key unit whose built avcC or hvcC would exceed
  65536 bytes; the track waits for the next one. After a dropped
  video unit the track skips to its next `KEY` unit, so every written picture
  decodes. Audio drops cost that unit only. `DISCONTINUITY` is written through
  unchanged.
- **Stream events.** A second `STREAM` before an input's first unit replaces
  the description; after it, the input ends (Matroska cannot change a track).
  A contract fault ends that input only; the file stays valid.
- **End.** When every input has ended (its `END`, or its producer hanging up),
  the queues empty, the last cluster and the Cues are written and drained, and
  the module finishes, hanging up `file`.

The output depends only on the parameters and each input's records. It never
depends on read sizes, drain speed, queue sizes or the target: a real
`fluxor run` and the host harness write the same bytes.

## MP4

`container: mp4` writes a progressive file with faststart (`ftyp`, `moov`,
`mdat`); `container: mp4_fragmented` writes `ftyp` + `moov` (with `mvex`),
then `moof` + `mdat` fragments, then `mfra` (`mp4_mux` r02 §8, §9).

- **Codecs.** H.264 (`avc1`; Annex B is converted to 4-byte lengths with the
  parameter sets moved into a built avcC, AUDs and repeated parameter sets
  dropped), H.265 (`hvc1`, or `hev1` for a received hvcC whose arrays are not
  all complete), VP8 (`vp08` + `vpcC`), AAC (`mp4a`, raw or ADTS), MP3
  (`mp4a`, object type 0x6B or 0x69) and Opus (`Opus` + `dOps`, 48 kHz clock,
  roll groups). PCMU and PCMA have no ISO BMFF sample entry: they refuse.
- **Timing.** Each track keeps its own clock as its media timescale, so no
  time is rounded; the movie timescale is the first audio track's clock. Edit
  lists put presentation time 0 at movie time 0 on every track, trimming
  priming (AAC, Opus pre-skip) and B-frame delay and delaying a late track.
- **Faststart** holds every sample until every input ends, then writes the
  file in one pass. The held cost (sample bytes + 16 each) is capped by
  `faststart_bytes`; over it the mux refuses and the file is empty.
- **Fragmented** writes the initial segment once every input has its first
  sample (or ended without one), then cuts fragments at the lead video
  track's key frames after `fragment_ms`, at `fragment_max_ms`, or at
  `fragment_bytes`. Its output meets the MSE byte-stream format.
- **Refusals.** MP4 refuses rather than drops: a contract fault, a codec rule
  broken, a time that goes backwards, a changed `STREAM` (an identical one is
  ignored) or a unit over `max_unit` stops the whole mux. Faststart then
  writes nothing; fragmented keeps the fragments that were complete and
  stops (no `mfra`). Leading non-key video and `TRUNCATED` units are skipped,
  not refused.

| Tag | Name | Default | Range | Meaning |
| --- | --- | --- | --- | --- |
| 14 | `faststart_bytes` | 16777216 | 65536 – 4294967295 | faststart held-cost cap (16 MiB of media + 16 a sample, about 60 s at 2 Mbit/s) |
| 15 | `chunk_ms` | 500 | 1 – 60000 | faststart interleave window |
| 16 | `fragment_ms` | 2000 | 0 – 3600000 | key-frame cut threshold |
| 17 | `fragment_max_ms` | 10000 | 1 – 3600000 | fragment duration cap |
| 18 | `fragment_bytes` | 4194304 | 1024 – 268435456 | fragment byte cap (16 a sample included) |
| 19 | `max_unit` | 1572864 | 1024 – 268435456 | largest access unit as received (1.5 MiB); larger refuses |
| 20 | `mfra_entries` | 16384 | 0 – 1048576 | `tfra` entries per track; 0 writes no `mfra` |
| 21 | `full_range` | unset (255) | 0, 1 | the `colr` / `vpcC` full-range flag |

Shared tags in MP4 modes: `queue_bytes` (5) is the per-input look-ahead of
fragmented mode (65536 – 67108864; its 4 MiB default is larger than the
spec's 1 MiB, which only costs memory); `language` (8) is one code for every
track; `colour_primaries` (12), `colour_transfer` (11) and `colour_matrix`
(9) are the `colr` / `vpcC` code points (0 – 254; 255 is unset), and any of
them or `full_range` set writes `colr` in every video sample entry.
`colour_range` (10) is Matroska's and is refused in MP4 modes; the other
Matroska parameters are ignored there. `full_range` is refused in Matroska
modes.

**Memory.** Faststart needs `faststart_bytes` plus `max_unit` and 128 KiB a
wired input; fragmented needs 2.25 × `max_unit` + `queue_bytes` + 128 KiB
a wired input, plus `fragment_bytes` + 1.25 × `max_unit` for the open
fragment and `mfra_entries` × 24 a track, and a 128 KiB output buffer. At
the defaults with all four inputs that is 23 724 128 bytes (22.6 MiB,
faststart) or 39 321 880 bytes (37.5 MiB, fragmented, with the shared
4 MiB `queue_bytes`); Matroska needs about 18.6 MiB. The module's arena is
40 MiB on every target, wasm included; raising `faststart_bytes`,
`max_unit` or `queue_bytes` past what fits fails `module_new` cleanly.

**Refusal details** (r02). A unit that leaves no NAL unit to write, an ADTS
frame with `channel_configuration` 0, an MPEG-2.5 MP3 header, a VP8 frame
under 3 bytes, an explicit AAC rate of 0, a length-prefixed configuration
without a readable SPS, too many parameter sets (H.264 31 SPS / 255 PPS,
H.265 16 VPS / 16 SPS / 64 PPS) and `pts` outside −2^53 … 2^53 all refuse.
In fragmented mode, a port that refuses before its first sample leaves the
file empty.

## Tests

`tests/harness/tests/mkv_mux.rs` holds the core (with this module's reader) to
every known-answer vector of r02 (29, byte-exact, each under four input
splits and drain sizes; r02's synthetic payloads are built in the test),
plus parameter refusal, backpressure and the
`STREAM`-after-a-unit rule. Payloads come from `fixtures/mkv_mux/`, made by
`fixtures/tools/gen_mkv_mux.sh` with the spec's own commands and checked
against its digests. `tests/harness/tests/mp4_mux.rs` holds the MP4 core to
all 43 `mp4_mux` r02 vectors (r01's 28 at their r02 digests and V28–V42;
byte-exact, the same four slicings), with
record streams from `fixtures/tools/gen_mp4_mux.sh` (checked against the
spec's input digests). `tests/harness/tests/mux_module.rs` runs the module:
a vector through its channels at several ring and drain sizes, an audio-only
graph, parameters through TLV, the WebM refusal, and a round trip through
`media_demux` over the four remux fixtures (descriptions and payloads
unchanged; times exactly the spec's millisecond rounding of the first pass).
It also runs `mkvinfo`, `ffprobe` and `ffmpeg -f null` over the muxed files
when they are installed, and compares their packets with the source's; and
for MP4, two vectors through the module at several ring and drain sizes,
parameters through TLV, a refusal, and the same round trip into both MP4
modes checked with ffprobe and ffmpeg.
