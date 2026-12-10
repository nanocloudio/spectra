# `encode_image` — image encoder (PNG, APNG, BMP, QOI, Y4M, GIF, JPEG)

`VideoRaster` regions in, an image file out, chosen by `container`:

- **PNG and APNG** come from the `png_enc` clean room
  (`.context/clean_room/png_enc/`, released specification r01, cited as
  `[spec r01 §x]` in those cores).
- **BMP, QOI and Y4M** come from the `simple_formats` clean room
  (`.context/clean_room/simple_formats/`, released specification r01, cited as
  `[spec r01 §x]` in those cores and as `[sf r01 §x]` in this module).
- **GIF**, still and animated, comes from the `gif_enc` clean room
  (`.context/clean_room/gif_enc/`, released specification r01, cited as
  `[spec r01 §x]` in that core and as `[gif r01 §x]` in this module).
- **JPEG**, baseline sequential JFIF, comes from the `jpeg_enc` clean room
  (`.context/clean_room/jpeg_enc/`, released specification r01, cited as
  `[spec r01 §x]` in that core and as `[jpeg r01 §x]` in this module).

The output is a pure function of the parameters and the frame contents
[spec r01 §1.3]. It never depends on how a frame was split into regions or
reads, on the order of damage rectangles, on step slicing, or on how fast the
consumer drains. The same input gives the same bytes on bcm2712, wasm and
linux.

The format work is not here. It lives in eight cores, `#[path]`-mounted from
`modules/common` so every consumer compiles the same bytes:

| Core | Owns |
| --- | --- |
| `raster_surface` | Placing admitted regions (bands or damage) into the retained surface, split-independently |
| `png_enc` | PNG and APNG: CRC-32, filters (`msad`), chunks, `IDAT`/`fdAT` packing, APNG change rectangles, delays, `repeat`/`extend` |
| `zlib_enc` | The zlib/DEFLATE compressor: presets, hash-chain match finding, lazy selection, exact block-type costs, package-merge code lengths |
| `bmp_enc` | BMP: `BITMAPINFOHEADER` 24-bit, bitfield RGB565, `BITMAPV5HEADER` RGBA, padded rows, either row order |
| `qoi_enc` | QOI: header, index hash, chunk choice (run, index, diff, luma, RGB, RGBA) |
| `y4m_enc` | YUV4MPEG2: stream and frame headers, RGB to Y′CbCr with the spec's 16.16 tables, chroma filters and siting for 4:2:0 (two sitings), 4:2:2 and 4:4:4 |
| `jpeg_enc` | Baseline JPEG (JFIF): T.871 colour conversion in 16.16 fixed point, edge replication and box chroma downsampling (4:4:4, 4:2:2, 4:2:0, grey), the direct integer DCT, quality-scaled Annex K tables, Annex K or per-frame optimal Huffman tables, restart markers. An MJPEG frame is the same bytes as a still |
| `gif_enc` | GIF89a: the fixed palette and median cut (with the exact shortcut for frames of few colours), ordered and Floyd–Steinberg dither, transparency, LZW with its clear policy, interlace, change rectangles, disposal, the loop block |

This module is the fluxor wrapper. It reads the raster record stream, admits
each region through the contract's own `Header::decode` and `Frames::admit`,
hands each completed frame to the writer, and drains the writer's bytes to
`file` under backpressure. It reads no input while a frame is being encoded,
because the frame is the writer's input [spec r01 §5.2].

Builds for bcm2712, wasm and linux. There is no rp2350 build: the default
surfaces alone are about 16 MiB, and no MCU workload names an image encoder
(rfc_encode E4 target rule).

## Ports

| Port | Direction | Content | Carries |
| --- | --- | --- | --- |
| `pixels` | in (0) | `VideoRaster` | Regions, RGB565 or RGBA8; facts `formats = [rgb565, rgba8]`, `regions = [damage, bands]`, `width`/`height` bound to `max_width`/`max_height` |
| `file` | out (0) | `OctetStream` | The PNG or APNG datastream, ending with `IEND`. The module finishes once it is drained |
| `requests` | in (1) | `ExchangeRequest` | Provider mode: CALLs, each a picture to encode (below) |
| `answers` | out (1) | `ExchangeResponse` | Provider mode: each CALL's answer, the file as its body |

An instance wires `pixels` and `file` (stream mode) or `requests` and
`answers` (provider mode), never both: the two modes share one encoder and
one heap, so a graph that needs both runs two instances. Any other wiring
refuses construction (`E_PARAM`).

## Provider mode: a file per CALL (`exchange`)

Stream mode writes one still and finishes. As an `exchange` provider
(`serve.rs`; fluxor `contracts/exchange.rs`) one instance writes a file per
request until its request channel ends, so a run that makes N files (a page
each, a device pixel ratio each) needs one instance.

**Request.** A CALL, verb 0 (no binding), with `content-type`
`application/vnd.nanocloud.fluxor.video-raster.v1` and a body of one
whole-surface `VideoRaster` record (`Header::whole`: the 20-byte header, then
every pixel), RGB565 or RGBA8. `accept` names the file: `image/png`,
`image/bmp`, `image/qoi` or `image/jpeg`, most wanted first; the first this
instance writes is answered. `*/*` and `image/*`, or no `accept` at all, take
`container`. Parameters on an entry (`q`) are not read; the target is not
read. Every other parameter applies as in stream mode (`level`, `filter`,
`bmp_format`, `quality`, `huffman`, …).

**Answer.** OK, with `content-type` `image/png` (or the file's type), and the
file as the body: a HEAD with MORE, then BODY records, the last without MORE.
The body never passes the credit the requester grants (`resp_credit`, then
CREDIT records); a requester granting a byte at a time is sent a byte at a
time. The bytes equal what `file` carries in stream mode for that one frame
with the same parameters (`tests/encode_image_exchange.rs` checks every
container). Refusals are raised (`RAISED`) and carry no body:

| Outcome | When |
| --- | --- |
| REFUSED | another op (PUBLISH, OPEN), a verb, BROADCAST, another `content-type`, an `accept` naming no file this instance writes; a BMP `bmp_format = rgb565` asked of RGBA8 pixels |
| TOO_LARGE | `surface_w` past `max_width` or `surface_h` past `max_height`, decided on the header before any pixel is granted; JPEG `huffman = optimal` past `optimal_max_pixels`; a surface the heap cannot hold |
| FAILED | a header that does not decode or is not a whole surface; a body that ends short of its header, or runs past it |
| BUSY | one CALL is served and four are held (below); the request may be repeated |

A file is written when its parameters are valid for it: with `opaque_alpha =
drop` a PNG provider writes PNG and QOI and refuses BMP and JPEG. `container`
itself must be `png`, `bmp`, `qoi` or `jpeg` with valid parameters, or
construction is refused.

**Concurrency.** One exchange is served at a time, because a surface can be
tens of MiB and the arena holds one. The contract lets a provider hold a body
back per exchange by granting no request-body credit ("a side that holds a
body back stops granting, and the other stops sending that exchange's body
and nothing else's"), so up to four further CALLs are held: each HEAD is read
(the channel carries every exchange, and a HEAD left unread would hold back
the records of the one being served, its CREDITs among them), kept whole with
its inline bytes, and granted nothing until its turn, oldest first. Response
credit a held CALL is given while it waits is kept. A sixth CALL at once is
answered BUSY at once. A BODY record for a held CALL is past its (zero)
credit and aborts it `CREDIT_OVERRUN`.

**Request-body credit.** The provider grants 64 KiB at a time, topped up as
bytes arrive, and once the header is admitted never past one byte beyond the
body its header states, so a body that runs long is seen to rather than left
waiting. Bytes past the credit granted abort the exchange `CREDIT_OVERRUN`.

**ABORT.** An ABORT from the requester ends its exchange wherever it is:
held, taking its body, or mid-answer. Its surface is freed, records held for
it are dropped, and nothing further is written for it.

**End.** When the request channel ends the instance answers what it can
still finish: an exchange whose body is whole is encoded and sent under the
credit it has. One still taking its body, or out of credit (no CREDIT can come
now), is aborted `PEER_GONE`. Then the module finishes.

**Memory (R2).** Nothing is sized by `max_width × max_height` in this mode:
those are bounds. Each exchange allocates its surface at its own
`surface_w × surface_h × bytes-per-pixel` once its header is admitted (and,
for `huffman = optimal`, the JPEG coefficient store at its own size), and
frees both when it ends. Shared for every exchange: the compressor (about
600 KiB), `idat_size + 128` of output assembly and `3 · max_width · 4 + 1` of
rows (PNG), a unit buffer of at most `5 · max_width + 23` bytes (BMP, QOI,
JPEG), and 40 KiB of records (the one being read and the four held). The
encoder state is made anew per exchange (the PNG writer and compressor reset,
a fresh BMP, QOI or JPEG writer), so nothing carries from one file to the
next. The declared arena is 32 MiB, so a surface of up to about 31 MiB fits
beside the shared buffers: 3840 × 2160 in RGB565 (16.6 MB) or 2560 × 2560 in
RGBA8 (26.2 MB), but not 3840 × 2160 in RGBA8 (33.2 MB), which needs a graph
that grants the instance a larger heap (`heap.arena_bytes`) or is answered
TOO_LARGE.

Wiring, beside a requester whose `encode`/`encoded` ports are an
`ExchangeRequest` output and an `ExchangeResponse` input:

```yaml
modules:
  - name: png
    type: encode_image
    container: png
    max_width: 3840
    max_height: 2160
wiring:
  - from: app.encode
    to: png.requests
  - from: png.answers
    to: app.encoded
```

## Parameters [spec r01 §1.4]

| Id | Name | Default | Meaning |
| --- | --- | --- | --- |
| 1 | `container` | `png` | `png` (one frame), `apng`, `bmp` (one frame), `qoi` (one frame), `y4m` or `gif` (frames until the end of input), `jpeg` (one frame) |
| 2 | `level` | `default` | `store`, `fast`, `default`, `max` |
| 3 | `window_bits` | 15 | 8–15: the DEFLATE window, `2^window_bits` |
| 4 | `filter` | `auto` | `auto` (`none` for `store`, else `msad`), `none`, `sub`, `up`, `average`, `paeth`, `msad` |
| 5 | `idat_size` | 8192 | Data bytes per `IDAT`/`fdAT`, 1–1048576 |
| 6 | `color_chunks` | `srgb` | `srgb` writes `sRGB` and `gAMA`; `none` omits them |
| 7 | `opaque_alpha` | `keep` | `drop` writes RGB (PNG) or labels the file 3-channel (QOI) when every alpha is 255. PNG and QOI only |
| 8 | `input_mode` | `bands` | `bands` (full-width tiling regions) or `damage` (rectangles on a retained surface, which starts black) |
| 9, 10 | `max_width`, `max_height` | 1920, 1080 | The largest surface accepted; they size the buffers |
| 11, 12 | `fps_num`, `fps_den` | 30, 1 | APNG and Y4M frame rate. Y4M writes it unreduced, e.g. `30000:1001` |
| 13 | `loop_count` | 0 | APNG `num_plays`; 0 loops forever. Also GIF's count with `gif_loop = count` (0–65535) |
| 14 | `damage_subrect` | `true` | APNG: write each frame as the bounding box of its changed pixels |
| 15 | `unchanged` | `repeat` | APNG: `repeat` streams and writes an unchanged frame as a 1×1 no-op frame; `extend` folds it into the previous frame's delay, holding output until the end |
| 16 | `frame_count` | 0 | APNG input frames. Required with `repeat`; with `extend`, 0 means until end of input |
| 17 | `hold_bytes` | 4194304 | `extend`'s hold buffer |
| 18 | `bmp_format` | `rgb24` | BMP: `rgb24` (what every reader takes), `rgba32` (V5 header, alpha kept) or `rgb565` (lossless for RGB565 input) [sf r01 §3.2] |
| 19 | `row_order` | `bottom_up` | BMP: `bottom_up` or `top_down` |
| 20 | `ppm` | 2835 | BMP: pixels per metre in both resolution fields; 0 is unspecified |
| 21, 22 | `sar_num`, `sar_den` | 1, 1 | Y4M sample aspect; `0:0` is unknown |
| 23 | `chroma` | `420jpeg` | Y4M: `420jpeg`, `420mpeg2`, `422`, `444`. Quote the last two in YAML (`"444"`), which otherwise reads them as numbers |
| 24 | `matrix` | `bt601` | Y4M: `bt601` or `bt709` |
| 25 | `range` | `limited` | Y4M: `limited` or `full` |
| 36 | `range_tag` | `full_only` | Y4M: when the header states the range with `XCOLORRANGE` [sf r02 §4.6]. `full_only` tags `range = full` streams (so ffmpeg reads them right), `always` tags both, `none` never |
| 26 | `colorspace` | `srgb` | QOI header byte: `srgb` or `linear` |
| 27 | `palette` | `median_cut` | GIF: `median_cut` (a palette per frame, exact for frames of at most `colours` colours) or `fixed` (a 251-colour cube and greys as the global table) [gif r01 §4] |
| 28 | `colours` | 256 | GIF median cut: 2–256, the transparent entry included [gif r01 §3.3] |
| 29 | `dither` | `none` | GIF: `none`, `ordered` (4×4 Bayer) or `fs` (serpentine Floyd–Steinberg) [gif r01 §5] |
| 30 | `transparency` | `auto` | GIF, RGBA8 input only: `auto` (alpha below 128 is transparent), `off`, or `threshold` (below `alpha_threshold`). RGB565 input has none [gif r01 §3.4] |
| 31 | `alpha_threshold` | 128 | GIF `threshold`: 1–255 |
| 32 | `gif_loop` | `auto` | GIF loop block: `auto` (loop forever when there are two or more frames, none for a still), `none`, or `count` (`loop_count`) [gif r01 §7.3] |
| 33 | `delay_cs` | 10 | GIF frame delay, hundredths of a second |
| 34 | `interlace` | `false` | GIF interlaced rows |
| 35 | `rect_opt` | `true` | GIF: write each frame after the first as the bounding box of what changed [gif r01 §8] |
| 37 | `quality` | 75 | JPEG: 1–100. Scales the T.81 Annex K tables; 50 is the tables themselves, 100 is every step 1 [jpeg r01 §7.2] |
| 38 | `subsampling` | `420` | JPEG: `444`, `422`, `420` or `grey` (luma only). Quote them in YAML (`"444"`) [jpeg r01 §5.1] |
| 39 | `restart_interval` | 0 | JPEG: MCUs per restart interval, 0–65535; 0 writes no `DRI` and no `RST` markers [jpeg r01 §8.6] |
| 40 | `huffman` | `standard` | JPEG: `standard` (the Annex K tables, streamed MCU by MCU) or `optimal` (tables built per frame, two passes over the kept coefficients) [jpeg r01 §9] |
| 41 | `optimal_max_pixels` | 2097152 | JPEG `optimal`: the largest `W·H` accepted, 1–268435456; it bounds the coefficient store [jpeg r01 §13.3] |
| 42 | `jfif` | `true` | JPEG: write the JFIF `APP0` segment [jpeg r01 §10.3] |
| 43 | `density_units` | 0 | JPEG JFIF units: 0 aspect ratio only, 1 dots per inch, 2 dots per cm |
| 44, 45 | `x_density`, `y_density` | 1, 1 | JPEG JFIF densities, 1–65535 |

A value outside its domain, or a forbidden combination (`drop` with `apng`,
`bmp`, `y4m`, `gif` or `jpeg`; `repeat` with `frame_count = 0`; `extend` with
`hold_bytes < 1024`; exactly one of `sar_num`, `sar_den` zero), refuses
construction (`E_PARAM`). So does a heap too small for the buffers that the
parameters size.

## End of input and errors [spec r01 §7]

- **End of input** is the `pixels` producer hanging up. A PNG ends after its
  one frame; later frames are discarded and logged once (`E_EXTRA_FRAME`).
  An APNG with `repeat` pads a short animation with no-op frames up to
  `frame_count` (`E_SHORT_ANIMATION`); an unfinished frame is discarded
  (`E_PARTIAL_FRAME`).
- **Terminal errors** are logged once. They stop output, so no `IEND` is ever
  written after one, and the module then discards input until its producer
  hangs up:
  - `E_FORMAT`, `E_GEOMETRY`, `E_SURFACE_CHANGE`, `E_RECT`, `E_BAND_ORDER`:
    a region the contract or the first surface refuses;
  - `E_PAYLOAD`: a malformed raster record;
  - `E_TRUNCATED`: input ended with no complete frame;
  - `E_HOLD_OVERFLOW`: `extend` ran out of hold buffer.

### BMP, QOI, Y4M, GIF and JPEG [sf r01 §1.6, §3.5, §4.7, §5.5; gif r01 §7.8–§7.10; jpeg r01 §3.3]

- A BMP, QOI or JPEG holds the first frame. Once it is written and drained the
  module finishes; later input is not read.
- Y4M and GIF write every frame until their input hangs up. A graph fed by
  `codec` sets `streams: 1` on it, or puts `frame_select` with a `count`
  between them, because by default `codec` keeps its output open (see
  `docs/guides/encoding.md`). With `gif_loop = auto`, the GIF's first frame
  is held until the second arrives or input ends, since the loop block
  before it depends on whether there is a second [gif r01 §11.3].
- A GIF `E_SURFACE_CHANGE` (or any terminal error after the first frame)
  closes the file at the last good frame with its trailer, a valid shorter
  GIF [gif r01 §7.10].
- `E_NO_FRAME`: input ended before any frame. The output is empty.
- `E_FORMAT_PARAM`: `bmp_format = rgb565` with an RGBA8 frame. No output.
- `E_GEOMETRY` (JPEG): `huffman = optimal` and the frame's `W·H` exceeds
  `optimal_max_pixels` [jpeg r01 §3.3]. No output.
- JPEG alpha is read and dropped, never composited [jpeg r01 §2.4]: two
  frames that differ only in alpha give the same file.
- A Y4M `E_SURFACE_CHANGE` leaves the stream header and the earlier frames,
  which is a valid shorter stream.
- No partial header, row or frame is ever written: every check precedes its
  unit.

## Memory [spec r01 §6.1]

In stream mode, allocated once, in `module_new`, from the parameters (provider
mode sizes its surfaces per exchange, above):
- two surfaces of `max_width · max_height · 4` (the second only for APNG);
- the compressor, about 600 KiB;
- `idat_size + 128` of output assembly;
- `3 · max_width · 4 + 1` of scanline rows;
- `hold_bytes` (only for `extend`).

BMP, QOI and Y4M allocate one surface and a unit buffer of at most
`5 · max_width + 23` bytes. They need none of the PNG buffers.

GIF allocates one surface, an index frame of `max_width · max_height`, a
48 KiB LZW dictionary and a unit buffer of `2 · max_width + 600`, plus, as the
parameters need them, a previous-frame copy of `3 · max_width · max_height`
(`rect_opt`), a 128 KiB histogram and 32 KiB nearest-colour memo
(`median_cut`), and `12 · max_width` of error rows (`fs`) [gif r01 §10]. At
1920×1080 with the defaults that is about 16 MiB.

JPEG allocates one surface and a unit buffer of about 10 KiB (one MCU needs
at most 2614 bytes) [jpeg r01 §13.2]. With `huffman = optimal` it adds the
coefficient store, 2 bytes per coefficient: 6, 4, 3 or 2 bytes per padded
pixel for `444`, `422`, `420` and `grey`, sized for the smaller of the padded
`max_width × max_height` and `optimal_max_pixels + 491745` pixels
[jpeg r01 §13.3]. At 1920×1080 that is 12.4 MB (`444`) or 6.3 MB (`420`).

The declared arena is 32 MiB, which holds the defaults (about 22 MiB).

## Tests

- `tests/harness/tests/zlib_enc.rs` and `png_enc.rs` hold the cores to every
  known-answer vector in spec r01 §3.13 and §8, byte for byte.
- `raster_surface.rs` covers region placement.
- `simple_image_enc.rs` holds the BMP, QOI and Y4M cores to every vector of
  `simple_formats` spec r01 §8.2–§8.4, byte for byte.
- `gif_enc.rs` holds the GIF core to every vector of `gif_enc` spec r01 §14
  (23 files, two of them 128×128 noise that fills the LZW table), byte for
  byte.
- `jpeg_enc.rs` holds the JPEG core to every vector of `jpeg_enc` spec r01
  §16 (zig-zag, colour, DCT blocks, quantisation and optimal Huffman tables,
  27 files) and the 24 quality-floor files of §15.3, byte for byte; where
  Pillow is installed it also checks §15.3's SSE and PSNR (exact) and that
  Pillow and ffmpeg decode every vector.
- `encode_image_jpeg.rs` drives JPEG through this module: all 27 vectors from
  whole frames and from bands, split and drain independence, the refusals.
- `codec_jpeg.rs` decodes this module's JPEGs with Spectra's own decoder.
- `encode_image_formats.rs` drives BMP, QOI, Y4M and GIF through this module
  from raster records: vectors, split and drain independence, a 48-byte
  output ring, and the error outputs.
- `codec_gif.rs` and `codec_bmp.rs` decode this module's GIFs and BMPs (all three layouts) with Spectra's own decoder.
- `encode_image_exchange.rs` drives provider mode: several CALLs (sizes
  differing call to call) answered with the stream-mode bytes for PNG, BMP,
  QOI and JPEG, a body split anyhow, credit honoured down to a byte at a
  time, every refusal, CALLs held and BUSY, ABORT mid-request, mid-response
  and while held, the request channel's end, and surfaces sized per request.
- `encode_image_module.rs` drives this module end to end: V6 and A1 from raster
  records; bands, damage rectangles and arbitrary read sizes giving identical
  bytes; a consumer that drains one byte a step; the terminal errors.
