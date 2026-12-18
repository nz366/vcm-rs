# vcm-rs - vibecoded chromium media, in unsafe Rust

> **Warning:** Linux only. Although the public API is safe Rust, the FFmpeg/SDL2
> FFI and audio callbacks use `unsafe` code.

A audio pull-based media player library and demo player: libavformat/libavcodec for
demuxing and decoding, SDL2 for output. It is a direct port of a C++ `vcm`
project, which is itself shaped after Chromium's `//media` stack. The C++ call
graph and hot path are kept: one `avcodec_receive_frame` per frame, one
`SDL_UpdateYUVTexture` per present, and no intermediate copy unless the pixel
format actually needs converting.

The Rust port keeps the Chromium names where Rust allows it (`Demuxer` /
`DemuxerStream`, `DecoderBuffer`, `VideoDecoder` / `AudioDecoder`, `VideoFrame`,
`AudioBuffer`, `VideoRendererSink`, `AudioRendererSink`, `VCMRenderer`).
Methods are `snake_case`; what were callbacks in Chromium are return values or
plain calls here.

```
container file
      |
      +--> Demuxer::video_stream() --> FfmpegDemuxerStream
      |         read(&mut DecoderBuffer)
      |              |
      |              v
      |        VideoDecoder::decode(DecoderBuffer)
      |              |  receive_frame(&mut VideoFrame)
      |              v
      |        VideoRendererSink::render(VideoFrame)
      |              ^
      |              |
      |        VCMRenderer::advance() / step_frame()
      |              |   (audio clock, seek, frame dropping)
      |              v
      +--> Demuxer::audio_stream() --> FfmpegDemuxerStream
                     read(&mut DecoderBuffer)
                          |
                          v
                    AudioDecoder::decode(DecoderBuffer)
                          |  receive_frame(&mut AudioBuffer)
                          v
                    AudioRendererSink::write(AudioBuffer)
                          |
   SDL device thread -----+--> speaker
```

## Pull-side inversions

| Chromium `//media` | vcm-rs | difference |
| --- | --- | --- |
| `media::Demuxer` | `Demuxer` / `FfmpegDemuxer` | one `AVFormatContext`; `video_stream()` / `audio_stream()` return borrowed raw stream pointers |
| `DemuxerStream::Read(ReadCB)` | `DemuxerStream::read(&mut DecoderBuffer, &mut String)` | returns the buffer instead of posting `ReadCB` |
| `media::DecoderBuffer` | `DecoderBuffer` | value type with `data`, `timestamp`, `duration`, `is_key_frame` |
| `media::VideoDecoderConfig`, `AudioDecoderConfig` | same names | container subset: size, codec, extradata, colour, rate/channels |
| `VideoDecoder::Decode` + `DecodeCB` | `VideoDecoder::decode` + `receive_frame` | two calls, matching avcodec send/receive |
| `media::AudioDecoder` | `AudioDecoder` | same split as video; output is interleaved S16 |
| `media::VideoFrame` | `VideoFrame` | owning frame; planar I420/NV12 or packed RGBA, plus colour metadata |
| `media::AudioBuffer` | `AudioBuffer` | interleaved S16 instead of float planar (SDL-native) |
| `VideoRendererSink::RenderCallback` | `VideoRendererSink::render(VideoFrame)` | caller pushes a frame; it is presented immediately |
| `AudioRendererSink::RenderCallback` | `AudioRendererSink::write(AudioBuffer)` | caller pushes PCM; `current_media_time()` is the audio clock |
| `media::Renderer` | `VCMRenderer` | `initialize`, `start_playing_from` / `seek`, `start`, `stop`, `set_volume`, `flush`; plus `advance` / `step_frame` |
| `media::AudioClock` | `AudioRendererSink::current_media_time()` | anchor timestamp plus frames played by the device (cpal default, SDL via feature) |

`DemuxerStream::read` returns a buffer rather than invoking a `ReadCB`, and
`*Decoder::decode` is paired with a pull of output rather than a posted
`DecodeCB`. That maps 1:1 onto `avcodec_send_packet` /
`avcodec_receive_frame`, and it means the caller owns the clock:
`VCMRenderer::advance` decides when to decode, wait, drop a late frame, or push
audio into the sink.

## API

* `Demuxer` -> `duration()`, `seek(Timestamp)`, `video_stream()`,
  `audio_stream()`. `FfmpegDemuxer` keeps one `AVFormatContext`; each
  `FfmpegDemuxerStream` has a small `VecDeque` so reading video does not lose
  audio packets (and vice versa). Streams are owned by the demuxer, so the
  renderer keeps their raw pointers.
* `DemuxerStream` -> `stream_type()`, `video_decoder_config()`,
  `audio_decoder_config()`, `read()`, `reset()`, `frame_duration()`. Returns
  `false` at EOF with an empty error, `false` with an error on failure.
* `VideoDecoder::create(config)` -> `decode(&DecoderBuffer)` (push one
  compressed unit), `receive_frame(&mut VideoFrame)` (pull one frame),
  `flush()`, `reset()`. libavcodec frame-thread parallelism is left at auto
  (`thread_count = 0`).
* `AudioDecoder::create(config)` -> the same pull shape. `swresample` converts
  float, planar and 24-bit layouts to interleaved S16, usable by any sink.
* `VideoFrame`: owns its `AVFrame` (freed on drop), exposes width/height,
  format, bit depth, colour space/range, timestamp/duration, plane pointers and
  strides. `clone_frame()` is explicit when a deep copy is wanted.
* `VideoFrameConverter`: swscale-backed conversion that honours the stream's
  colour matrix and range (BT.601/709/2020, limited/full).
* `VideoRendererSink` / `SdlVideoRendererSink`: `initialize(width, height)` then
  `render(frame)`; uploads into an IYUV/NV12/RGBA streaming texture, letterboxes
  and presents with optional vsync. `accurate_color` converts on the CPU.
* `AudioRendererSink`: `initialize(AudioParameters)` then
  `write(AudioBuffer)`. Two implementations share the same clock/ring contract:
  `CpalAudioRendererSink` (default, pure Rust) and `SdlAudioRendererSink`
  (built with `--features sdl-audio`). Both report position as an anchor plus
  frames played, count underrun frames, and fall back to a cheap channel mix /
  linear resampler if the device refuses the requested rate or layout.
* `VCMRenderer`: `initialize(path, video_sink, audio_sink, options)`, then
  `advance()` (paced tick), `run(seconds)` or `step_frame()` /
  `step_frame_backward()` (one frame, no pacing). Pause stops the audio device
  and freezes its clock at the current position; resume continues from that
  anchor instead of rewinding to the seek position. Backward stepping re-decodes
  from the preceding keyframe because video cannot be decoded in reverse. With
  audio it keeps the ring topped up and uses the device clock as master; frames
  more than 100 ms late are dropped. `start_playing_from` seeks both streams,
  flushes both decoders, then discards decoded output before the target while
  keeping reference frames. Audio-only files play through the same loop.

`Timestamp` is microseconds on the stream timeline (`i64`), with
`kNoTimestamp` / `seconds_to_timestamp` / `timestamp_to_seconds`.

## Audio sinks: cpal vs SDL

The default audio sink is the pure-Rust cpal sink. SDL is selected with
`--features sdl-audio` (`just build-sdl`). Both implement the shared
`AudioRendererSink` contract and SPSC ring/clock behavior.

See [`docs/sdl-vs-cpal.md`](docs/sdl-vs-cpal.md) for the full SDL vs cpal
comparison and the measured performance table.

## Safety and performance

The public API is ordinary safe Rust; the FFI layer is deliberately unsafe and
small. Bindgen generates the FFmpeg and SDL2 declarations at build time, so the
struct layouts always match the installed headers. The renderer and SDL
callbacks pass raw pointers to libav*/SDL; the ownership rules are:

* `FfmpegDemuxer` owns its `AVFormatContext` and both streams. Stream pointers
  stay valid until the demuxer is dropped; do not hold them across that.
* A decoded `VideoFrame` owns its `AVFrame` and frees it on drop. Plane
  accessors borrow for the lifetime of the frame. `render` does not copy 8-bit
  I420/NV12 frames; RGBA and colour-accurate paths convert into a temporary.
* Both audio sinks own one SPSC ring buffer. The device callback is the only
  consumer; `write`, `flush`, `start`, `stop` and the clock getter run on the
  player thread. cpal uses an `UnsafeCell<i16>` ring under the SPSC contract
  with `deactivate()` draining any in-flight callback before reuse; SDL uses a
  plain `i16` ring whose callback is paused before flush/drop.

Release builds use `opt-level = 3`, thin LTO and one codegen unit. On the
1280x720 AV1/AAC sample, `vcmplay --duration 1` renders 60 frames, decodes 51
audio frames and reports 0 underruns (C++ vcm: 59 / 44 / 0 under the same dummy
drivers). Software 2560x1440 H.264 decode cannot sustain 60 fps on this machine;
both implementations then fall behind and drop late frames, which is the
expected pull-loop behaviour rather than a port regression. Frame capture is
slower than playback because every frame is read back and written as PPM.

## Build

Needs a Rust toolchain, `pkg-config`, libclang (for bindgen), and the
development packages for libavformat, libavcodec, libavutil, libswscale,
libswresample, SDL2 and ALSA (required by the default cpal audio sink). On
Ubuntu, install the native build dependencies with:

```sh
sudo apt install build-essential pkg-config libclang-dev libavformat-dev \
  libavcodec-dev libavutil-dev libswscale-dev libswresample-dev libsdl2-dev \
  libasound2-dev
```

The build script asks `pkg-config` for include and link flags; set
`PKG_CONFIG_PATH` for a non-system sysroot, or
`VCM_FFMPEG_INCLUDE_DIR` as an extra FFmpeg include directory. If the crates
are already vendored/cached, keep `--offline`; otherwise drop it.

```sh
cargo build --release --offline
# or
just build
```

## Play

```sh
./target/release/vcmplay ~/Downloads/some-clip.mp4          # SDL window, video + audio
./target/release/vcmplay clip.mp4 --no-audio               # video only
./target/release/vcmplay clip.mp4 --volume 0.5 --start 20 # quieter, from 20 s
./target/release/vcmplay clip.mp4 --frames 30 --capture /tmp/f  # headless dump
SDL_VIDEODRIVER=dummy SDL_AUDIODRIVER=dummy \
    ./target/release/vcmplay clip.mp4 --duration 3        # no window, no sound card
```

Or run it through the justfile (`just run` builds the release binary first):

```sh
just run ~/Downloads/some-clip.mp4            # play with video + audio
just run clip.mp4 --hud                       # live perf overlay
just run clip.mp4 --no-audio --volume 0.5     # video only, quieter
just run clip.mp4 --frames 30 --capture /tmp/f  # headless frames
just run clip.mp4 --hidden --duration 3 --perf  # timed run, print metrics
```

The default audio sink is the pure-Rust cpal sink. Build with
`--features sdl-audio` (`just build-sdl`) to use the SDL audio sink in
`vcmplay`, tests and benchmarks instead. See [SDL vs cpal audio
sink](docs/sdl-vs-cpal.md) for the trade-offs and measured performance table.

Options: `--width`, `--height`, `--start`, `--duration`, `--frames`,
`--capture PREFIX`, `--capture-every N`, `--hidden`, `--accurate-color`,
`--no-audio`, `--volume`, `--no-vsync`, `--perf`, `--perf-json PATH`, `--hud`.
`--hud` draws a live performance overlay in the window with FPS, frame counts,
timeline, A/V drift, underruns, per-stage mean/p99 timings and process CPU/RSS.
Pressing `i` toggles the overlay; metrics are only collected at startup when
`--perf`, `--perf-json` or `--hud` is given, so toggling `i` without one of
those options shows empty stage statistics. Keys: space pause/resume,
left/right seek 5 s, `,`/`.` step one frame back/forward, `f` fullscreen,
`i` stats, q/Esc quit. The summary reports rendered/decoded/dropped/skipped
video frames, audio frames, underruns and A/V drift; `--perf` prints the full
report at exit and `--perf-json` writes the same metrics as JSON.

Performance collection is opt-in in the library as well. `VCMRendererOptions`
and the SDL video sink `Options` both have a `collect_perf: bool` field that
defaults to `false`. With collection disabled the renderer and sink select
no-op recorders that read no clocks for metrics and skip statistics updates;
ordinary playback counters and `perf_metrics()` / `reset_perf_metrics()` still
work, with empty stage and sink statistics (and no resource snapshot). Set
`collect_perf: true` on both to populate the full per-stage report, JSON, HUD
and sink timings.

## Test

```sh
cargo test --release --offline -- --test-threads=1
just test path/to/another-clip.mp4
```

The tests cover timestamp helpers, stream/config discovery, packet pull,
keyframe seek, video decode, I420/NV12/RGBA conversion, audio PCM decode, audio
sink format/rate conversion, forward and backward frame stepping, seek, and a
0.5 s audio+video playback. Video uses the SDL dummy driver; the default cpal
sink uses the system output device, and `--features sdl-audio` uses
`SDL_AUDIODRIVER=dummy` in tests. They run against the
default sample; set `VCM_TEST_CLIP` to test another file and `VCM_AUDIO_ONLY`
for the audio-only decoder path. If `just test` is given a clip, it exports
`VCM_TEST_CLIP`.

## Verified

`cargo test --release` passes on the AV1 1280x720@59.94 + AAC sample, the H.264
2560x1440@60 + AAC sample and the HEVC 1024x578@30 + Opus sample; the audio-only
M4A passes with `VCM_AUDIO_ONLY`. `vcmplay` was also run with the SDL dummy video
and audio drivers for timed playback and PPM capture, and audio-only playback
through the same `VCMRenderer::advance` loop.

## Publish to crates.io

Commit the release changes and make sure the version in `Cargo.toml` has not
already been published. Then authenticate and verify the package before
publishing:

```sh
cargo login
cargo publish --dry-run
cargo publish
```

The dry run builds the package, so the native dependencies listed under
[Build](#build) must be installed first.

## License

Licensed under either the Apache License, Version 2.0 or the MIT license, at
your option. See [LICENSE-APACHE](LICENSE-APACHE) and [LICENSE-MIT](LICENSE-MIT).