# mediasig

Compact visual and audio signatures for finding similar media, without
machine learning.

`mediasig` turns a video's sampled frames, its audio and a few container
numbers into a 160-byte signature, and ranks a library of signatures by a
weighted cosine over library-standardised values. It is pure data
processing: no file I/O, no decoders, no threads, and no allocation per
frame or per audio window once an extractor is set up.

| Family | Bytes | Input | Describes |
|---|---|---|---|
| Visual | 115 | 64×40 `rgb24` frames | colour histogram, colour layout, edge orientations and density, brightness, contrast, saturation |
| Container | 6 | geometry and packet sizes | aspect, orientation, duration, frame rate, motion and cut proxies |
| Audio | 38 | 16 kHz mono `f32` | MFCCs, spectral shape, loudness, silence, onset rate |

## Feeding it with ffmpeg

```sh
# Frames: one keyframe every 20 s is a good default (at least 32, at most 128).
ffmpeg -skip_frame nokey -i in.mkv -fps_mode passthrough -vf scale=64:40 -pix_fmt rgb24 -f rawvideo -
# Audio:
ffmpeg -i in.mkv -vn -ac 1 -ar 16000 -f f32le -
# Packets for the container values:
ffprobe -select_streams v:0 -show_entries packet=pts_time,size,flags in.mkv
```

Pipe the raw frames into `VisualExtractor::push_frame`, the audio bytes into
`AudioExtractor::push_le_bytes`, and each packet into `ContainerStats::packet`.
Then build a `Signature` and store its bytes alongside `LAYOUT_VERSION`.

## Testing and benchmarks

```sh
cargo test -p mediasig     # unit tests, proptests, doc tests, zero-allocation test
cargo bench -p mediasig    # whole-pipeline throughput and per-stage timings
```

Tests and benchmarks share deterministic, generated test media in
`fixtures/` (tones, noise, clicks, speech-like and music-like audio, scene
and pattern frames), so results are identical on every run and machine.
Optimised code paths keep their first, plain versions in the tests as
references.

The maths behind every value is explained, with diagrams, in the project's
"mediasig: the math" document.
