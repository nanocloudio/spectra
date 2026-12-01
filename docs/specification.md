# Spectra specification

## Product definition

Spectra is the shared home for portable audio, image, video, and
media-container algorithms in the nanocloud suite, packaged as modules
for the fluxor runtime. It lets Truffle, Grove, Zedex, and other
applications consume the same bounded codec modules without placing
application-level media code inside fluxor.

Spectra is a capability provider, not a media product, playback
service, session planner, emulator, storage system, or hardware
abstraction layer.

## Ownership

Spectra owns:

- portable demultiplexing and elementary-stream parsing;
- audio, image, and video codec algorithms;
- bounded sample, packet, frame, timestamp, and format descriptors
  needed by those algorithms;
- deterministic format conversion directly required at codec
  boundaries;
- codec capability declarations and target constraints; and
- `.fmod` packaging and OCI publication for Spectra modules.

Spectra does not own:

- the fluxor ABI, graph model, scheduler, channels, content-type
  registry, capability resolver, target descriptors, or
  platform-provider contracts;
- camera acquisition, display scanout, audio-device output, browser
  host shims, or board drivers;
- Truffle catalogues, media identity, playback intent, routing, or
  activity;
- Grove sessions, instruments, effects graphs, mixing policy, or
  distributed performance;
- Zedex emulation cores or the production of emulator audio/video
  events;
- Loam objects, Quantum delivery, or Lattice state; or
- general rendering, perception, inference, or application workflow
  semantics.

## Fluxor contract

Fluxor is authoritative for the wire-stable media surfaces, including
`OctetStream`, `AudioSample`, `AudioEncoded`, `VideoEncoded`,
`VideoRaster`, `VideoDraw`, `VideoScanout`, `MediaMuxed`,
`EventTimelineAudio`, and `EventTimelineVideo`, plus their rate
classes and capability vocabulary. Codec identity is deliberately not
part of that vocabulary: encoded surfaces are generic (`AudioEncoded`
carries any audio codec's access units, `VideoEncoded` any video
codec's), and codec identity travels in-band, in the record stream's
`STREAM` record (`abi::contracts::encoded`), with the codecs a port can
carry declared as `[ports.facts]`. [`docs/reference/media-surfaces.md`](reference/media-surfaces.md)
tabulates Spectra's role per surface.

Spectra manifests consume those names without assigning replacement
numeric identifiers. A media-contract change begins in fluxor and is
adopted by Spectra only after compatibility validation.

Spectra modules are ordinary position-independent fluxor modules. They
use bounded channels, explicit backpressure, declared memory and
record limits, target capability matching, and normal graph
activation. They must not add a second runtime or plugin ABI.

## The codec module

Source: `modules/app/codec/mod.rs`, `modules/app/codec/manifest.toml`.

The unified `codec` module has three inputs, of which a graph wires
exactly one. A file's bytes are sniffed; a record stream names its codec:

```text
encoded: OctetStream     (a file: sniffed)
    -> WAV / MP3 / AAC-LC (ADTS)   -> audio:  AudioSample
    -> BMP / GIF / PNG / JPEG / QOI -> pixels: VideoRaster
    -> Matroska + H.264 CBP        -> pixels: VideoRaster
audio_in: AudioEncoded   (records: STREAM names the codec)
    -> AAC (raw + ASC, or ADTS) / MP3 -> audio:  AudioSample
video_in: VideoEncoded
    -> H.264 (Annex B, or length-prefixed + avcC) -> pixels: VideoRaster
```

It declares two variants: `full` (every family) and `audio` (WAV, MP3,
AAC only — the `pixels` and `video_in` ports are omitted, so wiring
them in an image or video graph fails at config build, and the module
arena drops to 64 KiB). Declared targets are rp2350, bcm2712, wasm and
linux (the hosted `fluxor-linux` runtime);
each declared target is built by `fluxor modules build --all`.

Alongside it sit `g711` (the PCM ↔ G.711 bridge, µ-law or A-law, on the record stream) and the two BCM2712
HEVC bring-up modules, `hevc_probe` and `hevc_decode`, which drive the
SoC's hardware decode block directly. The bring-up modules answer
hardware questions; they are not deployable media decoders.

## The encoders

Source: `modules/app/encode_image/`, `encode_audio/`, `encode_h264/`,
`encode_hevc/`, `mux/` and `media_demux/`. Design: `.context/rfc_encode.md`
(private planning repository).

Encoders are the decoders' twins, one module per family. `encode_image` takes
`VideoRaster` regions and writes PNG, APNG, BMP, QOI, Y4M, GIF or JPEG to an
`OctetStream`; `encode_audio` takes `AudioSample` records and writes WAV, AAC,
MP3 or FLAC; `encode_h264` and `encode_hevc` take `VideoRaster` frames and
emit the encoded-media record stream, which `mux` writes into a Matroska, WebM
or MP4 file and `media_demux` reads back out of Matroska. Every
encoder follows one rule beyond the decoders' integer-only rule: **its output
bytes are a pure function of its version, its parameters and its input
content.** They never depend on how input was split, on step slicing, on
backpressure, or on the target, so a golden file measured on one target holds
on all of them. An encoder reads no clock and never measures its own cost.

Beside the encoders sit the raster stages that feed them. `frame_select`
(`modules/app/frame_select/`) assembles every frame into a retained surface
and passes the frames its parameters choose (`first`, `every`, `count`), each
as one whole region: the frame-grab graph is `codec` → `frame_select` →
`encode_image`. `frame_sequence` (`modules/app/frame_sequence/`) turns stills
into frames at a fixed rate, each still shown for a duration with no drift
over a long sequence: the stills-into-video graph is `codec` →
`frame_sequence` → a video encoder.

## Provider boundary

Portable algorithms may be shared with platform adapters, but platform
calls remain outside Spectra. For example, Matroska parsing belongs in
a reusable Spectra core while WebCodecs lifecycle, browser promises,
canvas presentation, and host shim calls remain fluxor WASM provider
responsibilities.

Hardware-accelerated decoders may satisfy Spectra codec capabilities
through fluxor providers. Provider selection and fallback are
deployment decisions and must not change the semantic media contract
silently.

## Correctness and bounds

Every codec declares:

- accepted containers, profiles, levels, channel layouts, pixel
  formats, and target families;
- maximum input record, frame, working-set, and output-write sizes;
- incremental parsing and end-of-stream behaviour;
- malformed-input and unsupported-feature errors;
- reset, seek, discontinuity, flush, and backpressure semantics; and
- its licensing provenance (see below).

Malformed or adversarial input must produce a bounded error, never
panic, overrun, allocate without a declared ceiling, or continue with
ambiguous state. A target declaration in a manifest is a claim that
the module builds and runs there, not an aspiration.

Decoders use integer arithmetic only. Modules on rp2040 and rp2350 are
built for the soft-float ABI with no floating-point routines to link
(fluxor keeps the rp2350 FPU off), so a decoder written in `f32` does not
build there; bcm2712, linux and wasm have native floating point, but a
second code path for them would need its own conformance evidence. One
integer path gives every target the same output, bit for bit, so a
conformance result measured on one target holds on all of them. Each
fixed-point format states its scale and the bound that keeps it inside
its integer type, beside the format's definition. Accuracy is held
against ffmpeg's floating-point decoders: within 2 LSB per sample on
every audio conformance stream (`tests/harness/tests/aac_decode.rs`,
`mp3_decode.rs`).

## Provenance and licensing

The repository licence is Apache-2.0. Each decoder's lineage, from its
source headers:

| Decoder | Lineage |
| --- | --- |
| H.264 (Constrained Baseline) | Mechanical Rust port of the h264bsd decoder (Apache-2.0), C names kept verbatim. |
| MP3 | Fixed-point implementation mirroring minimp3 (CC0): its transforms and loop shapes, each float constant replaced by an integer derived beside it. |
| AAC-LC | Clean-room implementation from a written decoder specification; no decoder source consulted by its author. Tables generated from the specification's formulas and codebook rows by `tools/gen/aac_tables.py`. |
| WAV, BMP, GIF, PNG, JPEG | Implemented in-tree against the published format specifications; no external decoder lineage. |
| QOI | Clean room `simple_formats`, released spec r01; written from it and from the QOI 1.0 specification's prose. No QOI or image library source consulted. Held to every decoder known-answer vector of the specification (`tests/harness/tests/qoi_dec.rs`). |
| Matroska demux | Clean-room implementation from RFC 8794 (EBML) and the Matroska specification; no reference code consulted. |
| FLAC | Clean room, written from RFC 9639 (the STREAMINFO MD5 from RFC 1321); no decoder source consulted. |
| G.711 | Companding per ITU-T Recommendation G.711. |
| BCM2712 HEVC bring-up | In-tree register model and command-list assembler for the SoC's decode block; no third-party code. |

Each encoder and muxer is produced under a two-team clean room, as the AAC-LC
decoder was: a specification written by one team, reviewed and released by a
gatekeeper, and implemented from the released text alone by an author who
read no encoder source. Records live in the private planning repository
(`.context/clean_room/<unit>/`); every constant in the tree cites a section of
its released specification.

| Encoder | Lineage |
| --- | --- |
| PNG, APNG (with the zlib/DEFLATE compressor) | Clean room `png_enc`, released specification r01; written from it and from RFC 1950, RFC 1951 and the W3C PNG Recommendation. No deflate, zlib or PNG library source consulted. Held byte-exact to every known-answer vector of the specification (`tests/harness/tests/{zlib_enc,png_enc,encode_image_module}.rs`). |
| BMP, QOI, Y4M | Clean room `simple_formats`, released specification r01; written from it and from the format documents it cites (the 1991 RIFF/DIB specification, Microsoft's bitmap-header documentation, the QOI 1.0 specification, the yuv4mpeg(5) manual page, ITU-R BT.601 and BT.709). No writer or library source consulted. Held byte-exact to every known-answer vector of the specification (`tests/harness/tests/{simple_image_enc,encode_image_formats}.rs`). |
| GIF (still and animated) | Clean room `gif_enc`, released specification r01; written from it and from GIF89a (CompuServe, 1990) and the papers it cites (Welch 1984; Heckbert 1982; Floyd and Steinberg 1976). No GIF, LZW or quantiser source consulted. Held byte-exact to every known-answer vector of the specification (`tests/harness/tests/{gif_enc,encode_image_formats}.rs`). |
| JPEG (baseline JFIF) | Clean room `jpeg_enc`, released specification r01. |
| AAC-LC | Clean room `aac_enc`, released specification r03. |
| MP3 (MPEG-1, MPEG-2 and MPEG-2.5 Layer III) | Clean room `mp3_enc`, released specification r05. |
| FLAC | Clean room `flac_enc`, released specification r01, over RFC 9639. |
| H.264 (Constrained Baseline) | Clean room `h264_enc`, released specification r02. |
| HEVC (Main, 8-bit 4:2:0) | Clean room `hevc_enc`, released specification r03. |
| Matroska, WebM and MP4 muxing | Clean rooms `mkv_mux` and `mp4_mux`, released specifications r02. |
| WAV (and RF64) | Clean room `simple_formats`, released specification r01; written from it and from the RIFF 1991 specification, Microsoft's `WAVEFORMATEX`/`WAVEFORMATEXTENSIBLE` documentation and EBU Tech 3306. No writer or library source consulted. Held byte-exact to every known-answer vector of the specification (`tests/harness/tests/{wav_enc,encode_audio_module}.rs`). |

The AAC-LC decoder is held to a stricter standard than a licence
header, because every open-source AAC decoder is copyleft or carries
ISO reference-code terms. It was produced under a two-team clean-room
protocol: a specification of the decoding process was written and
reviewed by people who had read existing decoders and the standard,
and the decoder was written from that specification alone by an author
who had read neither. The specification, the review record and the
audit of third-party decoders live in the private planning repository
(`.context/clean_room/aac/`); the tree carries the outcome — a decoder
whose every constant cites a section of that specification, tables
generated from it by `tools/gen/aac_tables.py`, and two proofs:
`tests/harness/tests/aac_decode.rs` (conformance against ffmpeg) and
`tests/harness/tests/aac_table_provenance.rs` (every table recomputed
or re-walked from committed data).

Some of the formats Spectra implements are, or have been, subject to
patents in some jurisdictions. Spectra's implementations are independent
work from the specifications above; the Apache-2.0 licence carries its
contributors' patent grant and no other, and whether a particular use
needs a further licence is for the distributor to determine.
`encode_h264` and `encode_hevc` are not published.

## Consumers

- Truffle resolves media objects and playback intent into compatible
  Spectra decode capabilities.
- Grove incorporates decoded streams into portable sessions and DSP
  graphs.
- Zedex emits its native A/V event surfaces and may use Spectra for
  recording, streaming, or encoded asset paths.

Consumers depend on public fluxor media contracts and Spectra
capability/module identity, never Spectra-private state or codec
internals.
