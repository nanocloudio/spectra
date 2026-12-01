# `media_demux` — a Matroska file to encoded-media record streams

A Matroska or WebM file in, the fluxor encoded-media record stream
(`abi::contracts::encoded`) out: video on `video`, audio on `audio`. It is the
remux half of convert (`rfc_encode` §4.3: demux → a muxer, no decode), and the
way to decode a Matroska file's audio, which `codec`'s file path does not do:
wire `media_demux.audio` to `codec.audio_in`.

The parser is Spectra's own Matroska demuxer (`modules/common/mkv_demux.rs`),
the one `codec` decodes video from. It takes the first H.264 or H.265 video
track and the first AAC, MP3 or Opus audio track, so a leading AC-3 or DTS
track does not hide a later AAC one. Choosing among several usable tracks
waits for T3.1b.4.

## Ports

| Port | Type | Carries |
| --- | --- | --- |
| `file` (in 0) | `OctetStream` | the file's bytes |
| `video` (out 0) | `VideoEncoded` | H.264 or H.265, length-prefixed, the file's avcC or hvcC as configuration |
| `audio` (out 1) | `AudioEncoded` | AAC (raw, the file's AudioSpecificConfig), MP3 (framed) or Opus (raw, the file's OpusHead) |

An unwired port drops its kind.

**Wiring `audio` into `codec.audio_in` is refused by the composer today**, and
rightly: the port may carry Opus, which `codec` does not decode. A graph
cannot yet narrow an instance's enumerated facts; fluxor's port-fact-defaults
RFC (F9) lets a parameter bind them. Until then `audio` feeds a consumer that
takes all three codecs, such as `mux`. The pairing itself is tested in the
host harness (`media_demux_codec.rs`), and a real run with the facts narrowed
by hand decoded `remux_av_laced.mkv` and `remux_mp3.mka` to WAVs of the right
rate and length. A track whose codec has no record-stream
codec byte (AC-3, E-AC-3, DTS, TrueHD, FLAC, Vorbis, PCM, MPEG-2 video) is
logged and dropped.

## Parameters

| Tag | Name | Default | Range | Meaning |
| --- | --- | --- | --- | --- |
| 1 | `fragment` | 4096 | 64–16384 | Largest `UNIT` payload; a longer access unit goes out as fragments |

## How it works

- **Video times** are the file's ticks on the file's own clock: 1 kHz for the
  usual millisecond `TimestampScale`. When the scale is not a whole rate, the
  clock is 1 MHz and each time is rescaled exactly.
- **Audio times** are on the sample clock (48 kHz for Opus). A laced block
  stores one time for many frames; each later frame follows the one before
  by its length, read from its first bytes (AAC: 1024 samples, or 960 when the
  AudioSpecificConfig says so; MP3: from the frame header; Opus: from the TOC
  byte, RFC 6716 §3.1). Rescaling is exact (`modules/common/ticks.rs`) and uses
  the scale in nanoseconds, so a file whose tick is not a whole rate (mkvmerge
  writes 22674 ns for 44.1 kHz MP3) does not drift.
- **Opus** times have the OpusHead pre-skip taken off. Matroska stores them
  with it included (its `CodecDelay`), and `pts` is presentation time.
- **Decode order.** Matroska stores no decode time, so `pts_minus_dts` is
  zero, and units go out in the file's order, which is decode order.
- **Fragments** are cut by payload count alone, so the records are the same
  however the file's bytes arrived and however fast the outputs drain.
- **Empty frames** (a block or laced frame with no bytes) are dropped, and the
  first is logged. This bounds the record bytes one input byte can produce,
  which is what lets the module feed the parser only as much as its outputs
  can hold.
- **End.** When the input ends, a unit still open is closed `TRUNCATED`,
  every stream that began gets `END`, and once both ports have taken their
  records the module finishes, hanging up its outputs. A container error ends
  it the same way.
- **Seeking and Cues** are not used: the input is a pipe, read forward.

The output depends only on the parameter and the file's bytes.

## Tests

`tests/harness/tests/media_demux_module.rs` checks each track's payloads against
ffmpeg's packets for the same fixtures (count, bytes and SHA-256), the times
of laced AAC and MP3 and of Opus, independence from read and drain sizes,
small fragments, an unwired port, and a cut file.
`tests/harness/tests/media_demux_codec.rs` decodes the records with `codec`: the
video exactly as `codec` decodes the file, and the audio exactly as `codec`
decodes the same frames as a bare ADTS or MP3 stream. Fixtures come from
`fixtures/tools/gen_remux.sh`.
