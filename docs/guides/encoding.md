# Encoding with Spectra

This guide runs Spectra's encoding graphs on a Linux host: re-encoding a still
as PNG, grabbing one frame of a video as PNG, converting audio to WAV, AAC,
MP3 or FLAC,
encoding video as H.264 or HEVC, and remuxing a Matroska file.
Each graph is a deployment
config piped into `fluxor run` on stdin, and the encoded file comes out on
stdout through `cli_out`.

Source: `modules/app/encode_image/` (PNG, APNG, BMP, QOI, Y4M, GIF and JPEG),
`modules/app/frame_select/` (frame choice), `modules/app/frame_sequence/`
(stills to frames), `modules/app/encode_audio/` (WAV, AAC, MP3 and FLAC), `modules/app/mux/`
(Matroska and WebM), `modules/app/encode_h264/` (H.264),
`modules/app/encode_hevc/` (HEVC),
`modules/app/media_demux/` (the demuxer that feeds it)
and `modules/app/codec/` (the decoder that feeds the rest). Design:
`.context/rfc_encode.md` §4.3 (private planning repository).

## Prerequisites

Follow the store setup in the repository [README](../../README.md), then build
the modules:

```sh
fluxor modules build --all
```

The examples read the fixtures under `fixtures/`, so run them from the
repository root.

## Re-encode a still as PNG

`codec` decodes the image to `VideoRaster` regions, `encode_image` writes them
as a PNG, and `cli_out` puts the file's bytes on stdout:

```sh
fluxor run - > spiral.png <<'EOF'
target: linux
tick_us: 100

modules:
  - name: asset
    type: host_asset_source
    path: fixtures/image/spiral.png

  - name: codec
    width: 256
    height: 256

  - name: enc
    type: encode_image
    max_width: 256
    max_height: 256
    level: max

  - name: out
    type: cli_out

wiring:
  - from: asset.stream
    to: codec.encoded
    rate: video
  - from: codec.pixels
    to: enc.pixels
    rate: video
  - from: enc.file
    to: out.bytes_in
EOF
```

`encode_image` finishes once its file's `IEND` is written and drained, and the
runtime exits when every module has finished. `level` picks the compressor
preset (`store`, `fast`, `default`, `max`). The encoder's
[README](../../modules/app/encode_image/README.md) lists every parameter.

### Other still formats

Set `container` on `encode_image` to write another format from the same graph:

- `bmp`: 24-bit by default, which every reader takes, Spectra's own decoder
  included. `bmp_format: rgba32` keeps alpha.
- `qoi`.
- `gif`: a 256-colour palette per frame by median cut (exact when the picture
  has at most 256 colours), or `palette: fixed` for one shared 251-colour
  palette, with `dither: ordered` or `fs` if wanted. Add `streams: 1` to
  `codec`: a GIF waits for input to end before it writes a still, because a
  second frame would make it an animation.
- `jpeg`: baseline JFIF, `quality: 75` and 4:2:0 by default. Like a BMP it
  holds the first frame and finishes once that is written.
  `subsampling: "444"` (or `"422"`, or `grey`) and `quality` from 1 to 100
  trade size for fidelity. `huffman: optimal` builds the Huffman tables for
  the picture (8% smaller on the spiral) at the cost of keeping the frame's
  coefficients, 3 bytes a pixel at 4:2:0 and 6 at 4:4:4, until it is
  written. Alpha is dropped. JPEG is lossy: the spiral decoded at 1920×1080
  and written at the defaults (136 KB) is 47 dB luma PSNR from what `codec`
  handed the encoder.

The re-encoded spiral, decoded by an independent reader, has the same pixels
as `codec`'s own decode of the original, in both lossless formats (BMP and
QOI).

### Several stills from one instance

Wired as above, `encode_image` writes one file and finishes. To write a file
per picture from one instance (a page each, a scale each), wire its
`requests` and `answers` ports instead of `pixels` and `file`: it is then an
`exchange` provider that answers each CALL, a whole-surface `VideoRaster`
record whose `accept` names `image/png`, `image/bmp`, `image/qoi` or
`image/jpeg`, with that file, until its requests end. Each answer is the same
bytes the stream ports write for that picture, and each surface is allocated
at the picture's own size, so `max_width` and `max_height` are only bounds.
The [README](../../modules/app/encode_image/README.md#provider-mode-a-file-per-call-exchange)
gives the outcomes, the credit rules and a wiring.

## Grab a frame from a video

`frame_select` sits between the decoder and the encoder and passes only the
frames its parameters choose. This grabs frame 5 (counting from 0) of the
synthetic test clip:

```sh
fluxor run - > frame5.png <<'EOF'
target: linux
tick_us: 100

modules:
  - name: asset
    type: host_asset_source
    path: fixtures/codec_av/tiny.mkv

  - name: codec
    width: 64
    height: 48

  - name: pick
    type: frame_select
    first: 5
    count: 1
    max_width: 64
    max_height: 48

  - name: enc
    type: encode_image
    max_width: 64
    max_height: 48

  - name: out
    type: cli_out

wiring:
  - from: asset.stream
    to: codec.encoded
    rate: video
  - from: codec.pixels
    to: pick.pixels
    rate: video
  - from: pick.frames
    to: enc.pixels
    rate: video
  - from: enc.file
    to: out.bytes_in
EOF
```

How the graph ends: once `count` frames have gone out, `frame_select`
finishes. That hangs up the encoder's input, so the PNG is completed and the
run exits without decoding the rest of the clip. The grabbed picture is the
same, pixel for pixel, as frame 5 of the clip decoded to the `linux_display`
file sink ([running.md](running.md) shows that sink).

Other selections:

- **Every 3rd frame as an APNG:** set `first: 0`, `every: 3`, `count: 4` on
  `frame_select`, and `container: apng`, `frame_count: 4`, `fps_num: 10`,
  `fps_den: 3` on `encode_image`. The ten-frame clip gives a four-frame
  animation of frames 0, 3, 6 and 9.
- **An animated GIF:** set `container: gif` on `encode_image` and either
  give `frame_select` a `count` or leave `frame_select` out and set
  `streams: 1` on `codec`. `delay_cs` sets the frame delay in hundredths of a
  second; each frame after the first is written as the rectangle that
  changed. The ten-frame clip gives a ten-frame GIF that loops forever.
- **A thumbnail sequence:** run the grab once per `first`.
- **Raw video as Y4M:** `container: y4m` on `encode_image` writes every frame
  it receives as YUV4MPEG2. Leave `frame_select` out and set `streams: 1` on
  `codec` (see [Ending a conversion](#ending-a-conversion)). `chroma` picks
  `420jpeg` (the default), `420mpeg2`, `422` or `444`; quote the last two
  (`chroma: "444"`), since YAML reads a bare `444` as a number.

- **A still as video:** put `frame_sequence` where `frame_select` is, with
  `fps_num: 30` and `duration_ms: 2000`, and `streams: 1` on `codec`. The
  picture becomes 60 identical frames; with `container: y4m` on
  `encode_image`, a 2-second YUV4MPEG2 clip. A slideshow is the same graph
  fed several stills.

Give `count` a value, or set `streams: 1` on `codec`. With `count: 0` and no
`streams`, `frame_select` passes frames until its input hangs up, and `codec`
never hangs up, so the graph never ends.

Selection is by frame index. A time-based choice waits for raster timestamps
(fluxor's raster-timing RFC, F5).

## Ending a conversion

`codec` decodes one file after another by default. When a file ends, it goes
back to detecting the next one and keeps its outputs open. That suits a player
fed by a bank, but a conversion should end when its file does. Set `streams` on
`codec` to the number of files to decode. After that many, `codec` finishes and
hangs up its outputs. The encoder then completes its file and the run exits.

## Convert audio to WAV

`encode_audio` writes the `AudioSample` stream that `codec` decodes as a WAV
file:

```sh
fluxor run - > out.wav <<'EOF'
target: linux
tick_us: 100

modules:
  - name: asset
    type: host_asset_source
    path: fixtures/audio/cmajor.wav

  - name: codec
    streams: 1

  - name: enc
    type: encode_audio
    length: hold

  - name: out
    type: cli_out

wiring:
  - from: asset.stream
    to: codec.encoded
    rate: audio
  - from: codec.audio
    to: enc.pcm
    rate: audio
  - from: enc.file
    to: out.bytes_in
EOF
```

`length: hold` buffers the file (up to `hold_bytes`, 4 MiB by default) so its
header carries exact sizes, which every reader takes. The default, `stream`,
writes the header first with unknown sizes, for output that must not wait.
Any input `codec` decodes works the same way, MP3 and AAC included. The
encoder's [README](../../modules/app/encode_audio/README.md) lists every
parameter.

## Convert audio to AAC

`codec: aac` on `encode_audio` writes AAC-LC instead: an ADTS file (`.aac`)
on `file`, and the same frames as an encoded-media record stream on its
optional `encoded` output, ready for `mux`:

```sh
fluxor run - > out.aac <<'EOF'
target: linux
tick_us: 100

modules:
  - name: asset
    type: host_asset_source
    path: fixtures/audio/cmajor.wav

  - name: codec
    streams: 1

  - name: enc
    type: encode_audio
    codec: aac
    bitrate: 128000

  - name: out
    type: cli_out

wiring:
  - from: asset.stream
    to: codec.encoded
    rate: audio
  - from: codec.audio
    to: enc.pcm
    rate: audio
  - from: enc.file
    to: out.bytes_in
EOF
```

The rate must be one of 8, 11.025, 12, 16, 22.05, 24, 32, 44.1 or 48 kHz;
any other refuses the stream (`E_RATE_RANGE`) and nothing is written.
`bitrate` is the CBR target in bit/s for all channels (0, the default, picks
64 kb/s per channel), at most 6 bits per sample per channel: above 288 kb/s
per channel the module refuses to construct (`E_PARAM`), and a `bitrate`
above `6 × rate × channels` refuses the stream with `E_RATE_RANGE` once its
rate is known; nothing is written either way. `rate_control: vbr` with `quality`
1–5 codes to a fixed quality instead. `channels: 1` codes the mean of left and right. The
stream starts with 1024 samples of encoder priming, which the record stream
carries as a first unit at `pts = −1024` so `mux` trims it. Wire
`enc.encoded` to `mux.audio` to put AAC in Matroska; with `packing: raw`, the
default, the AudioSpecificConfig travels in the stream header. Where only
AAC is wanted, `variant: aac` loads a build without the other codecs. The encoder's
[README](../../modules/app/encode_audio/README.md) lists every parameter.

## Convert audio to MP3

`codec: mp3` writes MPEG-1, MPEG-2 or MPEG-2.5 Layer III, by the input's
rate: a bare `.mp3` file on `file`, and the same frames as an encoded-media
record stream on the optional `encoded` output:

```sh
fluxor run - > out.mp3 <<'EOF'
target: linux
tick_us: 100

modules:
  - name: asset
    type: host_asset_source
    path: fixtures/audio/cmajor.wav

  - name: codec
    streams: 1

  - name: enc
    type: encode_audio
    codec: mp3
    mp3_bitrate: 192

  - name: out
    type: cli_out

wiring:
  - from: asset.stream
    to: codec.encoded
    rate: audio
  - from: codec.audio
    to: enc.pcm
    rate: audio
  - from: enc.file
    to: out.bytes_in
EOF
```

The rate picks the family: 32, 44.1 or 48 kHz is MPEG-1 (1152-sample
frames); 16, 22.05 or 24 kHz is MPEG-2 (576-sample frames); 8, 11.025 or
12 kHz is MPEG-2.5. There is no resampler. The rate is checked as for
every codec of `encode_audio`: a format record outside 1–768000 refuses the
stream at once (`E_RATE_RANGE`); the stream's rate (the last format record
before the first sample frame, else `sample_rate`) is checked once, when the
first frame arrives or the input ends, so a provisional rate replaced
before the audio starts does no harm. A stream rate outside the nine
refuses the stream (`E_RATE_RANGE`), and so does, for `cbr` and `abr`, a
`mp3_bitrate` its family lacks; nothing is written. The encoder is integer
arithmetic throughout, so the same bytes come out on every target, a
Cortex-M33 included.

Rate control (`mp3_rate_control`):

- `cbr` (default): `mp3_bitrate` kb/s in every frame, one of 32–320 at the
  MPEG-1 rates or 8–160 at the others (default 128, which both families
  have). A bitrate the stream rate's family lacks refuses the stream.
- `vbr`: each frame takes the smallest bitrate that holds what the
  psychoacoustic model asks for; `vbr_quality` 0 (best, about 200 kb/s on
  music at 44.1 kHz) to 9 (about 45 kb/s), default 4 (about 100 kb/s).
  `mp3_bitrate` is ignored.
- `abr`: variable frames steered to average `mp3_bitrate`.

VBR and ABR files open with a Xing frame (a frame count and a seek table),
CBR files with an Info frame. Two channels are joint stereo, mid/side
chosen frame by frame (`stereo: lr` for plain stereo); `channels: 1` codes
the mean of left and right. `crc: on` protects each frame; `reservoir: off`
disables the bit reservoir. The Info or Xing frame gives the frame count, a
seek table and the gapless delay and padding. By default (`info: hold`) the
file is held to the end to write it, up to `hold_bytes` (4 MiB, about four
minutes at 128 kb/s), after which it streams with a short Info frame;
`hold_bytes: 0`, like `info: stream`, writes the short form at once (no
error), and `info: none` writes none. `ffmpeg` ignores this encoder's
gapless fields and plays the file with 1057 samples of leading delay; the
record stream marks that delay as priming (`pts = −1057` for the first
frame), so `enc.encoded` wired to `mux.audio` trims it exactly (MP4 takes
MPEG-1 and MPEG-2 rates, Matroska all nine). Where only MP3 is wanted,
`variant: mp3` loads a build without the other codecs (about 48 KiB of
heap). The [README](../../modules/app/encode_audio/README.md) lists every
parameter.

## Convert audio to FLAC

`codec: flac` writes a lossless FLAC file on `file`:

```sh
fluxor run - > out.flac <<'EOF'
target: linux
tick_us: 100

modules:
  - name: asset
    type: host_asset_source
    path: fixtures/audio/cmajor.wav

  - name: codec
    streams: 1

  - name: enc
    type: encode_audio
    codec: flac

  - name: out
    type: cli_out

wiring:
  - from: asset.stream
    to: codec.encoded
    rate: audio
  - from: codec.audio
    to: enc.pcm
    rate: audio
  - from: enc.file
    to: out.bytes_in
EOF
```

The file decodes to exactly the 16-bit samples `encode_audio` received
(`channels: 1` codes the mean of left and right). Any rate from 1 to
65535 Hz, and any multiple of 10 Hz up to 655350 Hz, is accepted; another
rate (705.6 or 768 kHz, say) refuses the stream with `E_RATE_RANGE`, checked
as for every codec of `encode_audio`. `flac_level` picks the effort: 0
(fast, 1152-sample blocks, fixed predictors only), 1 (the default,
4096-sample blocks, LPC of orders 4 and 8) or 2 (best: every LPC order up
to 12, finer partitions, escaped partitions). `flac_block_size` overrides
the block (192 to 4608, a size of RFC 9639's table), and `flac_padding`
reserves up to 64 KiB of PADDING for a tag editor.

The STREAMINFO block at the head of the file carries the frame sizes, the
sample count and an MD5 of the samples, which exist only at the end. So by
default (`flac_streaminfo: hold`) the file is held to the end, up to
`hold_bytes` (4 MiB, about 40 seconds of 44.1 kHz stereo); a longer file
spills: it streams from that point with those fields written as unknown
(`E_HOLD_SPILL`), which decoders accept. `flac_streaminfo: stream`, or
`hold_bytes: 0`, writes the unknown form at once, with no error. The
encoder is integer arithmetic throughout, so the same bytes come out on
every target. FLAC has no encoded-media codec id in fluxor yet, so
`enc.encoded` cannot feed `mux`: wiring it with `codec: flac` refuses the
graph at construction (`E_PARAM`). `variant: flac` loads a build without
the other codecs (152 KiB of heap). The
[README](../../modules/app/encode_audio/README.md) lists every parameter.

## Video to H.264

`encode_h264` turns `VideoRaster` frames into H.264 Constrained Baseline as
an encoded-media record stream, which `mux` writes into Matroska (or MP4).
This makes a 2-second clip of a still: `codec` decodes the PNG,
`frame_sequence` repeats it at 30 frames a second, the encoder codes the
frames and `mux` writes the file:

```sh
fluxor run - > spiral.mkv <<'EOF'
target: linux
tick_us: 100

modules:
  - name: asset
    type: host_asset_source
    path: fixtures/image/spiral.png

  - name: codec
    width: 320
    height: 180
    streams: 1

  - name: seq
    type: frame_sequence
    fps_num: 30
    duration_ms: 2000
    max_width: 320
    max_height: 180

  - name: enc
    type: encode_h264
    max_width: 320
    max_height: 180

  - name: mux
    type: mux
    container: matroska

  - name: out
    type: cli_out

wiring:
  - from: asset.stream
    to: codec.encoded
    rate: video
  - from: codec.pixels
    to: seq.pixels
    rate: video
  - from: seq.frames
    to: enc.pixels
    rate: video
  - from: enc.encoded
    to: mux.video
  - from: mux.file
    to: out.bytes_in
EOF
```

The result is 11 KB (one IDR picture, then 59 pictures of skipped
macroblocks, since the frames do not change), level 1.3, and ffmpeg decodes
all 60 frames; the first is 42.0 dB luma PSNR (40.6 and 40.3 dB chroma)
from ffmpeg's own 4:2:0 conversion of the frame `codec` handed the encoder.

The defaults are the `balanced` preset at constant QP (`qp_i: 24`,
`qp_p: 26`). The parameters that matter most:

- `preset`: `fast` (Intra 16x16 only, a small diamond search; about 27
  frames a second at 640×360 on a Raspberry Pi 5), `balanced` (Intra 4x4,
  hexagon search, quarter-sample vectors; about 14), `thorough` (adds 16x8,
  8x16 and 8x8 partitions; about 4).
- `rate_control: cbr` with `bitrate` and `buffer_size`, or `vbr` with
  `max_bitrate` and `buffer_size` (constant QP until the peak-rate buffer
  runs low). Both signal an HRD the stream is guaranteed to satisfy.
- `gop` (IDR interval; 300 by default, 0 with `latency: low`),
  `intra_refresh` (a sweeping band of intra columns instead of IDR pictures,
  with recovery points a decoder can join at; needs `gop: 0`),
  `slice_max_bytes` (a slice byte cap for packet transports).
- `packing: length` writes length-prefixed NAL units with an avcC; the
  default is Annex B. `mux` takes either. Into `codec`'s `video_in`, set
  `max_payload: 4096`.

A `control` input takes force-IDR, set-bitrate and set-frame-rate records
at frame positions; its wire form is interim until fluxor's `EncodeControl`
contract exists. The module is not published (`[publish] withheld`).
The encoder's [README](../../modules/app/encode_h264/README.md) lists every
parameter.

## Video to HEVC

`encode_hevc` turns `VideoRaster` frames into HEVC Main (8-bit 4:2:0) as an
encoded-media record stream: an IDR picture at the start, at force-key
records and every `gop` pictures (300 by default), and P pictures predicted
from the previous picture in between, with deblocking and SAO. The H.264
graph above works unchanged with the encoder swapped:

```yaml
  - name: enc
    type: encode_hevc
    max_width: 320
    max_height: 180
```

The frames of that clip do not change, so after the first IDR picture
(4.5 KB) every CTU is static and each P picture is about 20 bytes: 6.4 KB
for the clip. `gop: 1` makes every picture an IDR picture (an all-intra
stream, 274 KB for this clip); ffmpeg decodes all 60 frames either way.

The parameters that matter most:

- `preset`: `fast` (no intra N×N partitions, at most 18 luma modes a
  block, a ±16-sample diamond motion search with half-sample refinement) or
  `balanced` (the default: N×N at 8×8, all 35 modes, a ±32-sample hexagon
  and diamond search, quarter-sample refinement). At 1920×1080 on a
  Raspberry Pi 5, moving textured content runs at about 1.1 frames a second
  in `balanced` and 1.3 in `fast`, panning content at 1.7 and 3.0; the
  encoder is built for stills, screen capture and short clips, not live
  1080p.
- `qp_i` and `qp_p` (constant QP, the default `rate_control: cqp`), or
  `rate_control: cbr` with `bitrate` and `buffer_size`: a frame-level QP
  controller under a signalled HRD the stream is guaranteed to satisfy.
- `gop` (IDR interval; 0 with `latency: low`), and `packing: length`
  (length-prefixed NAL units with an hvcC; the default is Annex B).
  Parameter sets are in band in every IDR access unit.
- `rate_control: vbr` with `max_bitrate` and `buffer_size`: `qp_i` and
  `qp_p` as long as a peak-rate buffer allows, a higher QP while it runs
  low, under the same guaranteed HRD as `cbr`.
- `intra_refresh: P` (with `gop: 0`): instead of IDR pictures, a band of
  intra CTB columns sweeps the picture every `P` frames or fewer, with a
  recovery point at each sweep start, so a receiver that joins or loses
  data recovers without an intra spike. The receiver's decoder must be able
  to start at a recovery point (ffmpeg can; many hardware decoders cannot,
  for which use `gop` or a force-key record when a receiver joins).
- `slice_max_bytes: M`: slices of at most `M` bytes each (before framing),
  for packet transports; SAO is off in that mode.

A `control` input takes force-key, set-bitrate and set-frame-rate records
at frame positions; its wire form is the interim one `encode_h264` uses.
B pictures and Main 10 wait for later revisions of the specification. The
module is not published (`[publish] withheld`). The encoder's [README](../../modules/app/encode_hevc/README.md)
lists every parameter.

## Remux a Matroska file

`media_demux` splits a Matroska or WebM file into encoded-media record
streams, and `mux` writes them into a new file, with no decode:

```sh
fluxor run - > out.mkv <<'EOF'
target: linux
tick_us: 100

modules:
  - name: asset
    type: host_asset_source
    path: fixtures/codec_av/remux_av.mkv

  - name: demux
    type: media_demux

  - name: mux
    type: mux

  - name: out
    type: cli_out

wiring:
  - from: asset.stream
    to: demux.file
  - from: demux.video
    to: mux.video
  - from: demux.audio
    to: mux.audio
  - from: mux.file
    to: out.bytes_in
EOF
```

The packets come through unchanged: `ffmpeg -i F -map 0:a -c copy -f data - |
sha256sum` gives the same digest for the source and the result, and the same
for `0:v`. Times are rounded to the millisecond, so a source timed on a finer
tick (mkvmerge's laced MP3) keeps every frame but not its sub-millisecond
offset. An audio-only file wires `demux.audio` alone; `mux` numbers tracks by
port, so its one track is track 2. Set `container: webm` for a WebM file (VP8
and Opus only; any other codec leaves the output empty and logs why).

For MP4, set `container: mp4` (progressive, `moov` before `mdat`, so the
file starts playing as it downloads) or `container: mp4_fragmented` (an
initial `ftyp`+`moov`, then `moof`+`mdat` fragments, then an `mfra` index;
what Media Source Extensions take). The packets come through unchanged here
too, and MP4 keeps each track's own clock, so nothing is rounded. `mp4` holds
the whole file until every input ends (up to `faststart_bytes`, 16 MiB by
default; more refuses and writes nothing), so long or live captures want
`mp4_fragmented`. MP4 carries H.264, H.265, VP8, AAC, MP3 and Opus; G.711
belongs in Matroska.

`mux` writes forward only: the header waits until every wired input has its
first unit, clusters go out whole, and the Cues index comes last, so the
output can go to a pipe. It finishes once every input has ended. The module's
[README](../../modules/app/mux/README.md) lists every parameter: cluster
length, cues, languages per track, colour tags and UID seeding.

## Using the published stacks

Spectra publishes three stacks (`packaging/stack/`), the substitutable units
of `rfc_encode` §4.3. A graph includes one by name and wires its exports, so
the encoder or muxer behind it can change without the graph changing:

| Stack | Module | Exports | Params |
| --- | --- | --- | --- |
| `still_encoder` | `encode_image` | `pixels` in, `file` out | `container`, `max_width`, `max_height`, `quality` |
| `audio_encoder` | `encode_audio` | `pcm` in, `file` out | `length`, `channels` |
| `muxer` | `mux` | `video`, `audio`, `video2`, `audio2` in, `file` out | `container` (`matroska`, `webm`, `mp4`, `mp4_fragmented`), `cues`, `language` |

The remux above, through `muxer`:

```yaml
include:
  - stack: muxer
    as: mux
modules:
  - name: asset
    type: host_asset_source
    path: fixtures/codec_av/remux_av_laced.mkv
  - name: demux
    type: media_demux
  - name: out
    type: cli_out
wiring:
  - from: asset.stream
    to: demux.file
  - from: demux.video
    to: mux.video
  - from: demux.audio
    to: mux.audio
  - from: mux.file
    to: out.bytes_in
```

A still as JPEG includes `still_encoder` with `params: { container: jpeg,
max_width: 256, max_height: 256, quality: 90 }` in place of `encode_image`.
A stack forwards only its listed params; a graph that needs another of the
module's parameters declares the module itself.

## Determinism

An encoder's output bytes depend only on its version, its parameters and the
input frames' contents. They never depend on how the decoder split frames
into regions, on how fast `cli_out` drains, or on the target, so a file
written by one target is a golden for all of them. The harness holds the PNG
cores to the clean-room specification's known-answer vectors byte for byte.
