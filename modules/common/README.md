# `modules/common` — shared format cores

Pure, `no_std`, I/O-free container and codec cores, free of `unsafe`. One home
per algorithm, mounted — never linked — by everything that needs one: Spectra's
`.fmod` modules and the driver tools.

This is a **source tree**, not a crate: it publishes as `spectra-common`, the
downstream equivalent of Fluxor's SDK. Sibling projects do not define crates,
so the `spectra-cores` crate that used to hold these files is gone, along with
the root workspace it anchored.

Same shape as the shared-core tree in wave, with one deliberate
difference: Wave's cores are `include!`d, so they may carry
no inner attributes and no test module. Spectra's are **`#[path]`-mounted**
instead, which keeps each file byte-identical across every build *and* lets a
core keep its own `#![allow(...)]`. The cost is that `include!` is not available
for a core that has inner attributes — see [Mount rules](#mount-rules).

## The `crate::` idiom

Cores reference each other as `crate::hevc`, `crate::bitreader`, and so on. That
looks like a crate dependency and is not one: every consumer mounts the cores it
needs **at its own crate root**, so `crate::` resolves to that root in each. In a
PIC module the crate root *is* the module root; in `tools/hevc` it is the
crate's `lib.rs`. One file, several builds, no `cfg`.

Mount a core anywhere other than the root and its sibling paths break — which is
why `codec/container/mod.rs` can mount `mkv_demux` under `container::matroska`
(it has no `crate::` references) while `hevc.rs` must sit at the root of
`hevc_decode`.

## What is here

| Core | Owns | Mounted by |
| --- | --- | --- |
| `bitreader` | RBSP bit reader (emulation-prevention aware) shared by the H.264 and H.265 front ends | `hevc_decode` |
| `mkv_demux` | Clean-room incremental Matroska/EBML demuxer, sink-driven | `codec` (as `container::matroska`) |
| `mkv_es` | Matroska → elementary-stream adapter (T3.1.2) | no module yet |
| `es` | The elementary-stream boundary — the container/decoder seam (`EsSink`, Annex B framing) | no module yet |
| `g711` | ITU-T G.711 µ-law companding | `g711` |
| `flac_dec` | FLAC decoder (RFC 9639, clean room): metadata, CRC-checked frame headers and frames, every subframe and residual coding, all channel assignments at 4–32 bits, lockstep interleaved reconstruction in bounded state, STREAMINFO MD5 (RFC 1321) | `codec` (as `audio::flac_dec`) |
| `flac_enc` | FLAC encoder (`flac_enc` clean room, spec r01, over RFC 9639), split under `flac_enc/`: input model, stereo assignment, constant/verbatim/fixed/LPC subframes, wasted bits, integer window, autocorrelation and Levinson–Durbin, exact Rice search with escapes, frame CRCs, STREAMINFO with MD5 (RFC 1321), hold and spill; bounded units | `encode_audio` |
| `anim_canvas` | Animated-image compositing on an RGBA8 straight-alpha canvas: GIF/APNG disposal (clear, save, restore a region), `SOURCE` and exact-integer `OVER`, and the delay and play-count rules Firefox 150 shows (pinned by the codec README's oracle), with the `timing` record layout | `codec` (as `image::anim_canvas`) |
| `jpeg_strip` | Bounded-memory strip JPEG decoder (baseline JFIF, T.81/T.871, in-tree from the specifications): 4 KB input window, MCU-atomic resumable decode, scaled IDCT at 1/1–1/8 with chroma at picture resolution, crop-skipping, exact area-weighted Fill/Fit downscale, RGB888 or error-diffused RGB565 rows; EXIF orientation applied (mirrors and flips by line direction and order, quarter turns as columns); progressive at 1/8 with no coefficient store (marker pass, then up to four DC scans in lockstep through `Seek`-refilled cursors); caller lends all working memory | `strip_image` |
| `strip_out` | The strip image decoders' shared output stage: Fill/Fit layout, exact integer area downscale, RGB888 or Floyd–Steinberg RGB565, EXIF orientation (line direction and order, columns for quarter turns), the EXIF IFD0 orientation parse | `jpeg_strip`, `png_strip`, `strip_image` |
| `inflate` | Streaming zlib/DEFLATE inflater (RFC 1950/1951, in-tree from the RFCs): resumable at symbol granularity with rollback, caller-lent 32 KiB window, Adler-32 checked, 2.8 KB state | `png_strip`, `strip_image` |
| `png_strip` | Bounded-memory strip PNG decoder (W3C PNG, in-tree): chunks taken apart as bytes arrive, every colour type and depth, tRNS and alpha over a background, Adam7 at 1/8 from pass 1, eXIf orientation, scanlines below the crop never decoded; output through `strip_out` | `strip_image` |
| `strip_job` | One picture job from a store's bytes to `VideoRaster` regions under a Truffle RFC 0010 B.2 recipe: job and result records, recipe to decoder parameters, JPEG/PNG sniffing, the job loop over a `Source` (absolute-offset reads, retry) and a `Sink` (partial writes), one-line damage regions with `FLAG_LAST` on the frame's last, frames closed in the background colour past a failure; the feature `jpeg_only` builds it without `png_strip` and `inflate` | `strip_image` |
| `raster_surface` | Retained-surface assembly of admitted `VideoRaster` regions (bands or damage), split-independent, with per-frame damage | `encode_image`, `frame_select`, `encode_h264`, `encode_hevc` |
| `zlib_enc` | zlib/DEFLATE compressor (`png_enc` clean room, spec r01 §2–§3): presets, hash chains, lazy selection, exact block costs, package-merge | `encode_image` |
| `png_enc` | PNG and APNG writer (`png_enc` clean room, spec r01 §4–§5): CRC-32, filters, chunk packing, APNG change rectangles and delays | `encode_image` |
| `bmp_enc` | BMP writer (`simple_formats` clean room, spec r01 §3) | `encode_image` |
| `qoi_enc` | QOI encoder (`simple_formats` clean room, spec r01 §5, with the QOI 1.0 document for the procedure r01 redacted) | `encode_image` |
| `y4m_enc` | YUV4MPEG2 writer with RGB to Y′CbCr conversion (`simple_formats` clean room, spec r01 §4) | `encode_image` |
| `gif_enc` | GIF89a writer: fixed palette and median cut, dithers, LZW, change rectangles and disposal (`gif_enc` clean room, spec r01) | `encode_image` |
| `h264_enc` | H.264 Constrained Baseline encoder (`h264_enc` clean room, spec r02), split under `h264_enc/`: colour conversion, intra/inter decisions and partitions, motion search, transform and quantisation, CAVLC, deblocking, levels, rate control and HRD, refresh | `encode_h264` |
| `hevc_enc` | HEVC Main, 8-bit 4:2:0 encoder with its reconstruction core, IDR and low-delay P pictures, intra refresh, slice caps (`hevc_enc` clean room, spec r03), split under `hevc_enc/`: colour conversion, intra and inter prediction, merge and AMVP lists, motion search, transforms and quantisation, CABAC, residual and inter syntax, deblocking, SAO and its decision, quadtree and mode decisions, refresh constraints, slicing, levels, caps, rate control (`cqp`, `cbr`, `vbr`) and HRD, parameter sets, SEI and hvcC | `encode_hevc` |
| `hevc` | H.265 high-level syntax — VPS/SPS/PPS, slice headers, RPS, `pred_weight_table` | `hevc_decode` |
| `hevc_cabac` | CABAC context-variable initialisation (H.265 §9.3.2.2) | no module yet |
| `hevc_ctx_init` | CABAC context-initialisation array for the BCM2712 phase-1 engine | no module yet |
| `hevc_slice_msg` | Phase-1 slice-parameter message words (spec §7.3) | `hevc_decode` |
| `hevc_phase1` | Phase-1 (entropy) command-list assembly, incl. WPP | `hevc_decode` |
| `hevc_program` | Phase-2 launch programming (spec §10, §11) | `hevc_decode` |
| `hevc_bcm2712` | BCM2712 HEVC register-value encoding | `hevc_decode` |
| `hevc_detile` | Output surface: column-tiled NV12 → linear (nv12 / p010) | `hevc_decode` |
| `hevc_dpb` | Decoded-picture-buffer slot management (spec §9) | no module yet |
| `hevc_v4l2` | Parsed syntax → stateless-decode control structures | no module yet |

"No module yet" is a legitimate resting state here, unlike in Wave — a core
lands here as soon as it is worth exercising on the host, which is usually one
rung of the bring-up ladder before the bare-metal driver mounts it.
`es`/`mkv_es` are the exception: they are the *target* design of
`docs/reference/elementary-stream.md`, ahead of the pipeline that will use them.

A core that names a sibling **inside one module** (as `png_enc` names
`zlib_enc`) does so as `super::<core>`, not `crate::<core>`. `super::`
resolves wherever the two are mounted side by side: a module root, the
harness root, or a harness crate that mounts the module as a submodule.

## Mount rules

A module consumes a core in exactly one of two ways, and which one is not a
free choice:

- **`#[path]`** — the default, and required when the core carries inner
  attributes (`#![allow(...)]`). rustc rejects inner attributes when a file is
  macro-spliced into a `mod` body, so `include!` on such a core fails to
  compile. `es`, `hevc_bcm2712`, `hevc_v4l2` and `mkv_demux` carry them today.
- **`include!`** — only for a core with no inner attributes, when the mounting
  module needs the core's items in its own namespace rather than a submodule.

The rule to hold: a core with inner attributes must never be reached by
`include!`.

Cores must also stay free of `__aeabi` helpers that do not link on the 32-bit
PIC targets — a `u64` division or a float cast is enough. The whole tree is compiled together
for `thumbv8m.main-none-eabi` as a gate, because a module build compiles only
the cores it happens to mount; that combined build's generated root also carries
the `#![no_std]` and `#![forbid(unsafe_code)]` the retired crate root used to
assert, so both properties are still enforced somewhere.

## Why this tree exists

Fluxor's WASM video adapter used to compile the Matroska demuxer straight out of
the codec module's private directory — a hard source coupling from a platform
provider into an application module. The parser now has one home, and both
the PIC module and the host tools reach it from here.
