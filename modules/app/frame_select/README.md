# `frame_select` — choose frames from a raster stream

`VideoRaster` in, the chosen frames out. It is the frame-grab stage
(`codec` → `frame_select` → `encode_image`) and the decimator ahead of a video
encoder (`rfc_encode` §4.2, §4.3).

It counts the frames its input completes and passes frame `first`, then every
`every`-th frame after it, `count` of them. Selection is by frame index. The
raster stream carries no timestamps until fluxor's raster-timing RFC (F5)
lands; a time-based mode joins this one then.

## How it works

- **Every frame is assembled.** Each admitted region is placed into a retained
  surface (`modules/common/raster_surface.rs`), chosen or not, because a damage
  frame updates the surface that the frames before it left. A new surface
  starts black.
- **A chosen frame goes out whole.** When its `LAST` region is in, the frame is
  written as one region covering the surface (`Header::whole`), streamed in
  pieces no larger than the output ring takes. The output is whole frames only,
  whatever the input's regions were, and never a partial frame. Input is not
  read while a frame is going out.
- **Faults** follow the contract. A record that `Header::decode` or
  `Frames::admit` refuses is discarded and counted (logged once), the frame in
  progress is abandoned and not counted as a frame, and the module scans
  forward for a header of the current surface (`find_header`).
- **End.** After `count` frames have gone out, the module finishes, which hangs
  up its output; a grab therefore ends the encoder's input. With `count = 0`
  it finishes when its input hangs up. A frame still unfinished then is
  dropped and logged.

The output depends only on the parameters and the input's frame contents:
never on how the input was split into records or reads, nor on how fast the
output drains.

## Ports

| Port | Direction | Content | Carries |
| --- | --- | --- | --- |
| `pixels` | in (0) | `VideoRaster` | Regions, bands or damage, RGB565 or RGBA8 |
| `frames` | out (0) | `VideoRaster` | Chosen frames, each one whole region (`FLAG_LAST`, no damage), in the input's format |

## Parameters

| Id | Name | Default | Meaning |
| --- | --- | --- | --- |
| 1 | `first` | 0 | Index of the first frame passed (0 is the first complete frame) |
| 2 | `count` | 1 | Frames passed; 0 passes to the end of input |
| 3 | `every` | 1 | Pass every `every`-th frame from `first`; at least 1 |
| 4, 5 | `max_width`, `max_height` | 1920, 1080 | The largest surface accepted; they size the retained surface |

`every = 0`, or a `max_width` or `max_height` of 0 or above 16384, refuses
construction (`E_PARAM`). So does a heap too small for
`max_width · max_height · 4` bytes.

## Targets

bcm2712, wasm and linux. There is no rp2350 build: the default surface is
about 8 MiB, and no MCU workload names a frame grab.

## Tests

`tests/harness/tests/frame_select_module.rs` covers:
- choosing by index, stride and count, and `count = 0`;
- a chosen damage frame carrying the retained surface;
- RGBA8;
- identical output whatever the input split and drain rate, including an
  output ring smaller than one frame;
- fault resynchronisation;
- parameter refusal.
