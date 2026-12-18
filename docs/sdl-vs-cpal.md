# SDL vs cpal audio sink

Audio output is selected at compile time; the renderer and audio clock code are
shared between the two sinks.

- **cpal** (`CpalAudioRendererSink`) is the default sink and is always available.
- **SDL** (`SdlAudioRendererSink`) is built by enabling the `sdl-audio` feature:
  `cargo build --release --offline --features sdl-audio` or `just build-sdl`.

## Comparison

| | cpal (default) | SDL (`--features sdl-audio`) |
| --- | --- | --- |
| Implementation | Pure-Rust `cpal` 0.15; native WASAPI/CoreAudio/ALSA/AAudio backends | C `SDL2` audio device callback |
| Feature / build | Always available | `cargo build --features sdl-audio` / `just build-sdl` |
| Device ownership | `!Send` stream lives on a dedicated audio thread; `write` talks to an `Arc<Shared>` | Raw `userdata` pointer into the sink; callback runs on SDL's audio thread |
| Ring copy | SPSC plain `i16` ring with bulk `memcpy`; `UnsafeCell` guarded by acquire/release counters and an in-flight callback drain | SPSC `i16` ring with bulk `memcpy`; callback and player update atomic counters |
| Device format | Picks i16/f32/etc., converts samples in the callback; arbitrary device sample formats accepted | Requests interleaved S16; SDL handles backend format conversion |
| Rate/layout fallback | Linear resampler / channel mix in the sink | Linear resampler / channel mix in the sink |
| Pause/resume | `Stream::play/pause` best effort plus an `active` gate for exact silence | `SDL_PauseAudioDevice` |
| Device recovery | Audio thread supervises stalls/errors, reopens the same ring with fallback devices and backoff | Reopen is handled by SDL/application; no supervisor loop |
| Linux buffers | cpal `Default` unless `Options::device_buffer_frames` is set | 1024-frame device chunks |
| Headless/tests | Uses the real default device (no dummy backend) | Works with `SDL_AUDIODRIVER=dummy` |
| Dependencies | Pure Rust audio library (ALSA on Linux), no SDL audio subsystem | SDL2 audio already linked with SDL2 video |

## Performance

Measured on the 1280x720@60 H.264/AAC synthetic clip on this machine (release
build; microbenchmarks are noisy under machine load):

| Metric | cpal (default) | SDL (`sdl-audio`) |
| --- | ---: | ---: |
| `renderer/playback_av` FPS | 58.0 | 57.9 |
| Playback dropped / underruns | 0 / 0 | 0 / 0 |
| Mean A/V drift | 20.11 ms | 8.91 ms |
| Native write (48 kHz/2 ch, 1024 frames) | ~3.2M writes/s (~6.5 GS/s, < 1 µs/write) | ~6.3M writes/s (~13.0 GS/s) |
| Resample write (44.1 kHz/1 ch → 48 kHz/2 ch) | ~47k writes/s (~48 MS/s) | ~52k writes/s (~53 MS/s) |

Both sinks sustain real-time playback with identical frame rate and zero
underruns. cpal's per-write microbenchmark is roughly 2× slower than SDL's
native path, but at sub-microsecond per 1024-frame buffer it remains several
orders of magnitude faster than real time. cpal's higher reported A/V drift is
from its Linux 25 ms default device buffer/latency estimate, not from a
playback stall.

Use SDL when minimum drift/tighter device buffering or `SDL_AUDIODRIVER=dummy`
is required; use cpal as the portable, pure-Rust default.

## Reducing cpal A/V drift

The reported drift is not long-term crystal drift. cpal's `current_media_time()`
only advances when the device callback runs, so video pacing follows a
stepwise clock and overshoots a frame deadline by roughly half a callback
period. The latency compensation also samples ALSA's delay before the callback
writes its new chunk, while `played_frames` already includes that chunk, which
can put the reported audible position up to one callback chunk ahead.

### Smaller device buffer

`Options::device_buffer_frames` controls this directly on Linux. cpal's ALSA
backend turns `Fixed(n)` into an `n`-frame buffer with `n/4`-frame periods.

Measured on the same 3 s synthetic clip with a temporary bench override:

| `device_buffer_frames` | Effective period | Mean abs drift | Underruns |
| --- | ---: | ---: | ---: |
| default (25 ms period / 100 ms buffer) | 25 ms | 20.11 ms | 0 |
| `1024` | ~5.3 ms | 1.79 ms | 0 |
| `2048` | ~10.7 ms | 3.72 ms | 0 |
| `4096` | ~21.3 ms | 8.23 ms | 0 |
| `8192` | rejected/fallback | 20.11 ms | 0 |

`Some(2048)` cuts drift to ~3.7 ms with zero underruns in this test. `Some(1024)`
is lower still, but small fixed ALSA buffers can xrun under PipeWire/Pulse, so
longer soak testing is needed before making it the default.

### Smoother clock (recommended long-term)

Instead of shrinking the device buffer and increasing xrun risk, make the cpal
clock continuous between callbacks:

1. In `render`, record an audible-position anchor and `Instant::now()` at each
   callback.
2. Compute the anchor from `played_frames` *before* adding the new callback
   chunk, minus ALSA's delay, so it reflects what is actually audible.
3. In `current_media_time`, extrapolate linearly from that anchor at the
   sample rate since the callback, resyncing on every callback.

That gives sub-millisecond pacing granularity even with the safe 25 ms/100 ms
buffer, and removes both the half-period overshoot and the one-chunk latency
bias. Low-pass filtering cpal's latency estimate (`ts.playback -
ts.callback`, ultimately ALSA `snd_pcm_delay()`) can reduce remaining jitter,
though it is secondary to callback-period quantization.

## Reproduce

```sh
cargo build --release --offline                  # cpal default
cargo build --release --offline --features sdl-audio

cargo bench --offline --bench vcm_bench -- --filter audio_write
cargo bench --offline --features sdl-audio --bench vcm_bench -- --filter audio_write

cargo bench --offline --bench vcm_bench -- --filter renderer/playback_av
cargo bench --offline --features sdl-audio --bench vcm_bench -- --filter renderer/playback_av
```
