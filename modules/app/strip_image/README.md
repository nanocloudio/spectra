# `strip_image` — strip picture builder

Jobs in, pictures out. A job names a byte range of a `storage.object` key and a
Truffle RFC 0010 Appendix B.2 recipe. The picture comes out on `pixels` at the
recipe's extent, one line at a time, and is never held whole. It is the
builder of RFC 0010 §5.5, on any node that has the bytes.

The work is done by shared cores, mounted by `#[path]` so the host tests
compile the same bytes:

| Core | Does |
| --- | --- |
| `strip_job` | job and result records, the recipe, the regions, and the job loop |
| `jpeg_strip` | baseline JPEG, and progressive JPEG at 1/8 |
| `png_strip` (over `inflate`) | PNG of every colour type and depth, and Adam7 at 1/8 (`full` only) |
| `strip_out` | crop, area downscale, RGB565 error diffusion, EXIF orientation |

This module is the fluxor wrapper. It reads the channels, opens and reads the
object, and applies backpressure.

## Variants

| Variant | Feature | File | Reads |
| --- | --- | --- | --- |
| `full` (default) | none | `strip_image.fmod` | JPEG and PNG |
| `jpeg` | `jpeg_only` | `strip_image-jpeg.fmod` | JPEG |

A graph selects one with `variant: jpeg` on the module entry. Both take the
same parameters, records and ports, so a graph moves between them unchanged,
and both produce the same bytes from a JPEG.

`jpeg` carries no `png_strip` and no `inflate`, so it has no 32 KiB history and
no scanlines as wide as the source. It is for a node whose PNGs another node
builds. A PNG given to it ends `UNSUPPORTED`, with kind PNG, before any region.

| rp2350 | `full` | `jpeg` |
| --- | --- | --- |
| `.fmod` | 85,209 B | 54,105 B |
| stack, deepest path | 4,232 B (PNG inflate) | 1,544 B (JPEG scan layout) |
| heap at 480 × 4,096, a 4-line strip | 128,002 B | 28,256 B |

## Ports

| Port | Direction | Content | Carries |
| --- | --- | --- | --- |
| `jobs` | in (0) | `OctetStream` | job records; one runs at a time, the rest wait in the ring |
| `pixels` | out (0) | `VideoRaster` | one damage frame per picture; facts `formats = [rgb565, rgba8]`, `regions = [damage]` |
| `results` | out (1), optional | `OctetStream` | one 28-byte result record per job |

Resource: `storage.object`, read.

## Records

All integers are little-endian. `modules/common/strip_job.rs` is the reference.

A **job** has this layout:

- `"SIJ1"`
- `job_id` u32
- `recipe`: 16 bytes, B.2
- `offset` u64
- `length` u32, where 0 means to the end of the object
- `key_len` u16, 1–200
- `key`

A record that is not a job is skipped up to the next possible magic, and the
skip is logged once.

A **result** follows the job's last region:

- `"SIR1"`
- `job_id` u32
- `outcome` u8
- `kind` u8: 1 JPEG, 2 PNG
- `orientation` u8
- `flags` u8: transposed, reduced (1/8), filled
- `src_w`, `src_h` u16
- `dst_w`, `dst_h` u16
- `decoded` u16: lines decoded
- 2 reserved bytes
- `detail` i32: the store's answer when the store refused

The outcomes:

| Code | Outcome |
| --- | --- |
| 0 | OK |
| 1 | NOT_IMAGE |
| 2 | TRUNCATED |
| 3 | CORRUPT |
| 4 | UNSUPPORTED |
| 5 | TOO_LARGE |
| 6 | NO_MEMORY |
| 7 | BAD_RECIPE |
| 8 | WRONG_PRODUCER |
| 9 | SOURCE |
| 10 | BAD_JOB |

## Recipes

| B.2 field | This builder |
| --- | --- |
| `profile` | `thumb`, `view` and `pan` are built. A `sheet` (many pictures on one surface) is `UNSUPPORTED`. |
| `format` | 1 `rgb565_ed` → `rgb565` regions. 3 `rgba8` → `rgba8` regions with alpha 255. 2 (ordered dither) and encoded formats are `UNSUPPORTED`. |
| `orientation` | 0 applies EXIF. 1 keeps the stored orientation. |
| `fit` | 0 fill, 1 fit (never enlarged). 2 (focus point) is a centre fill until a decoder reads a focus point. |
| `producer`, `producer_version` | Must be 1 and 1. Anything else is `WRONG_PRODUCER`, because a derivative keyed for another builder must not be built by this one. |

## Regions

Each picture is one `VideoRaster` damage frame on a surface of its own size, as
shown.

- **Lines.** Every output line is a region of one line: a row `(0, y, w, 1)`,
  or a column `(x, 0, 1, h)` when an EXIF quarter turn is applied.
- **`FLAG_LAST`.** The frame's last line carries it, so a presenter with frame
  memory swaps the whole picture at once.
- **Failures.** A frame that has begun is always closed. If decoding fails
  after the first line, the remaining lines are sent in the `background`
  colour. A job that fails before its first line sends no region.

## Parameters

| Id | Name | Default | Meaning |
| --- | --- | --- | --- |
| 1 | `max_extent` | 640 | the largest recipe width or height; sizes the line buffers |
| 2 | `max_source_width` | 4096 | the widest PNG (two 16-bit RGBA scanlines), and the widest progressive JPEG (one MCU row of DC) |
| 3 | `max_pixels` | 67108864 | the largest source W·H accepted |
| 4 | `units_per_pause` | 8 | MCUs or PNG scanlines between decoder pauses |
| 5 | `step_budget` | 32 | decoder events per step at most |
| 6 | `input_bytes` | 2048 | read-ahead per `RANGE_GET` |
| 7 | `background` | 0x000000 | RGB behind PNG transparency, and for lines a failed picture never decoded |
| 8 | `strip_bytes` | 30720 | the JPEG strip: lines of an MCU row, reduced horizontally, at three bytes a pixel; at least two lines of `max_extent` |

### The JPEG strip

An MCU row is up to 16 lines: `v_max · N` for scale `N/8`. A strip that holds
them all decodes every MCU row once; the default holds 16 lines of 640. A
shorter strip decodes an MCU row that does not fit once per band of lines it
holds. It seeks back to where the row's data starts, so the bytes out are the
same and only the time changes. A picture with shorter lines than
`max_extent` gets more lines from the same bytes.

A 4:2:0 picture's MCU row, for a 480-line extent:

| Source width | Scale | MCU row |
| --- | --- | --- |
| under 960 | 1/1 | 16 lines |
| 960 to 1,919 | 1/2 | 8 lines |
| 1,920 to 3,839 | 1/4 | 4 lines |
| 3,840 and up, and progressive | 1/8 | 2 lines |

So four lines (5,760 B at 480) decode every camera-sized picture once.
Measured on the host, two bands took about 1.3 to 1.5 times as long as one,
and four took 2 to 3 times as long.

The heap is the manifest's `heap_per_param` rule, so a graph pays for its own
parameters. In `mod.rs`, `heap_rule` gives the figure and assertions hold it
over every buffer `module_new` allocates:

| Part | `full` | `jpeg` |
| --- | --- | --- |
| per pixel of `max_extent` | 28 B | 25 B |
| per pixel of `max_source_width` | 18 B | 2 B |
| per byte of `input_bytes` | 1 B | 1 B |
| per byte of `strip_bytes` | 1 B | 1 B |
| base | 33,026 B | 256 B |

- Per pixel of `max_extent`: the row, PNG's strip line (`full` only), the
  accumulators, the dither error, and the region.
- Per pixel of `max_source_width`: two of the widest PNG scanlines, and a
  progressive JPEG's row of DC.
- The base: the inflate history, and slack for the allocator.

For `full` the rule is a bound, not exact. JPEG's strip and the PNG scanlines
are never in use at once, but one linear rule must cover both. At the
defaults the rule gives 157,442 B, and `jpeg`'s 57,216 B.

The state block holds one job, about 14 KiB in either variant; the JPEG decoder
is the larger part of it. A `const` copies the job and the decoders into place,
so they are never staged on the stack.

## Store

- **Opening.** The object is opened with `GET` on the job's first read and read
  with `RANGE_GET` at absolute offsets, so a progressive JPEG's seeks are just
  reads elsewhere.
- **`RETRY`.** A `RETRY` from either call is asked again on a later step, with
  the same request.
- **Closing.** The handle is closed with the contract's `CLOSE` and with
  `provider_close`, when the job ends.
