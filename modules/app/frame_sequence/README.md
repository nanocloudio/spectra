# `frame_sequence` — stills to frames at a fixed rate

`VideoRaster` stills in, frames at a fixed rate out. It is the stills-into-video
stage (`codec` → `frame_sequence` → a video encoder, `rfc_encode` §4.2, §4.3):
a picture held for a time, or a slideshow.

Each frame its input completes is a still. Each still is shown for
`duration_ms`, at `fps_num / fps_den` output frames a second, or for exactly
`frames_per_still` frames when that is set. Every output frame is one whole
region of the still it shows.

## How it works

- **Timing without drift.** With `duration_ms`, still `i` covers the time
  `[i·D, (i+1)·D)`, and output frame `k` falls at `k · 1000 · fps_den /
  fps_num` ms. Frame `k` shows the still whose interval holds its time. Both
  sides are compared as exact integers, so a long slideshow at 30000/1001
  never drifts: three 1 s stills give exactly 30 frames each. A still shorter
  than one frame interval may get no frame at all; the first such still is
  logged.
- **Assembly** is `frame_select`'s. Each admitted region is placed into a
  retained surface (`modules/common/raster_surface.rs`), so damage input works.
  A new surface starts black.
- **Output** is not paced: frames go out as fast as the consumer takes them.
  The encoder after this stage takes the frame rate as its own parameter (for
  example `fps_num` on `encode_image`). Raster timestamps arrive with fluxor's
  raster-timing RFC (F5). Input is not read while a still's frames are going
  out.
- **Faults** follow the contract, as in `frame_select`. A refused record is
  discarded and counted (logged once), the still in progress is abandoned, and
  the module scans forward for a header (`find_header`).
- **End.** When the input hangs up, the last still's frames go out and the
  module finishes, which hangs up its output. A still unfinished then is
  dropped and logged. A graph fed by `codec` sets `streams` on it, so its
  input ends.

The output depends only on the parameters and the input's frame contents:
never on how the input was split into records or reads, nor on how fast the
output drains.

## Ports

| Port | Direction | Content | Carries |
| --- | --- | --- | --- |
| `pixels` | in (0) | `VideoRaster` | Regions, bands or damage, RGB565 or RGBA8 |
| `frames` | out (0) | `VideoRaster` | Frames, each one whole region (`FLAG_LAST`, no damage), in the input's format |

## Parameters

| Id | Name | Default | Meaning |
| --- | --- | --- | --- |
| 1, 2 | `fps_num`, `fps_den` | 30, 1 | The output frame rate; neither may be 0 |
| 3 | `duration_ms` | 1000 | How long each still is shown |
| 4 | `frames_per_still` | 0 | When not 0, exactly this many frames per still, and `duration_ms` is ignored |
| 5, 6 | `max_width`, `max_height` | 1920, 1080 | The largest surface accepted; they size the retained surface |

`fps_num = 0`, `fps_den = 0`, `duration_ms = 0` with `frames_per_still = 0`,
or a `max_width` or `max_height` of 0 or above 16384, refuses construction
(`E_PARAM`). So does a heap too small for `max_width · max_height · 4` bytes.

## Targets

bcm2712, wasm and linux. There is no rp2350 build: the default surface is
about 8 MiB, and no MCU workload names stills into video.

## Tests

`tests/harness/tests/frame_sequence_module.rs` covers:
- `frames_per_still`;
- duration timing at 30 fps and at 30000/1001, without drift;
- stills shorter than a frame interval;
- identical output whatever the input split and drain rate, including an
  output ring smaller than one frame;
- parameter refusal.
