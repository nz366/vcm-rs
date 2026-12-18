# Latest Benchmark Results

- **Updated**: `2026-12-18T19:13:30Z`
- **Commit**: `7fa9f81` (`master`)
- **Toolchain**: `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Clip**: `/tmp/vcm_bench_720p60_3s.mp4`

| Benchmark | Samples | Mean (ms) | p50 (ms) | p95 (ms) | Max (ms) | Throughput | Δ vs prev | Notes |
| --- | ---: | ---: | ---: | ---: | ---: | --- | ---: | --- |
| `demux/video_packets` | 3 | 2.356 | 2.491 | 2.730 | 2.750 | 76402 pkts/s (1988.1 MiB/s) | — | 180 pkts/pass |
| `demux/audio_packets` | 3 | 3.884 | 3.620 | 4.536 | 4.597 | 36561 pkts/s (11.9 MiB/s) | — | 142 pkts/pass |
| `decode/video` | 540 | 0.496 | 0.362 | 0.883 | 19.572 | 2015.0 fps (1857.0 MP/s) | — | h264 1280x720 |
| `decode/audio` | 426 | 0.015 | 0.014 | 0.016 | 0.029 | 1465.2x realtime (140.66 MS/s) | — | aac 48000 Hz 2 ch |
| `convert/i420_to_bgra` | 100 | 0.493 | 0.504 | 0.523 | 0.596 | 2028.4 fps (6.96 GiB/s) | — |  |
| `convert/i420_to_bgra_vec` | 100 | 0.504 | 0.507 | 0.598 | 0.650 | 1984.4 fps (6.81 GiB/s) | — |  |
| `convert/i420_to_rgba` | 100 | 0.505 | 0.507 | 0.590 | 0.632 | 1981.7 fps | — |  |
| `convert/i420_to_nv12` | 100 | 0.073 | 0.068 | 0.106 | 0.140 | 13769.5 fps | — |  |
| `sink/sdl_video_yuv` | 100 | 0.924 | 0.900 | 1.212 | 1.436 | 1082.1 fps | — | convert=0.000ms upload=0.471ms present=0.452ms |
| `sink/sdl_video_accurate_color` | 100 | 1.275 | 1.279 | 1.447 | 1.483 | 784.6 fps | — | convert=0.494ms upload=0.196ms present=0.584ms |
| `sink/cpal_audio_write_native` | 500 | 0.000 | 0.000 | 0.001 | 0.022 | 2713719 writes/s (5557.7 MS/s) | — | 48000Hz/2ch -> 48000Hz/2ch |
| `sink/cpal_audio_write_resample` | 500 | 0.021 | 0.020 | 0.024 | 0.518 | 46677 writes/s (47.8 MS/s) | — | 44100Hz/1ch -> 48000Hz/2ch |
| `renderer/step_frames` | 120 | 1.234 | 1.208 | 1.545 | 2.858 | 810.3 fps | — | demux=0.025ms dec=0.018ms ren=1.187ms |
| `renderer/seek_and_step` | 12 | 16.651 | 16.777 | 19.586 | 19.898 | 60.1 seeks/s | — | seek + keyframe preroll to first target frame |
| `renderer/playback_av` | 36 | 14.722 | 1.573 | 42.581 | 42.855 | 67.9 fps | — | sink=cpal rendered=36 dropped=0 underruns=0 drift_abs=25.30ms |

## Resource Usage (Isolated Child Process)

| Benchmark | Frames | Wall (ms) | CPU % | User (ms) | Sys (ms) | Peak RSS (MiB) | RSS Delta (MiB) | Threads | Ctx Sw (vol/invol) | Δ Peak RSS | Notes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `resource/playback_av_1s` | 58 | 1064.0 | 33.4% | 271.10 | 84.67 | 118.48 | +27.30 | 1 | 221/14 | — | dropped=0 underruns=0 |
| `resource/step_120_yuv` | 120 | 220.1 | 235.2% | 460.62 | 57.16 | 114.31 | +60.86 | 1 | 40/15 | — | direct YUV upload |
| `resource/step_120_accurate_color` | 120 | 266.4 | 212.5% | 513.44 | 52.78 | 117.12 | +58.60 | 1 | 49/12 | — | swscale RGBA upload |

## `renderer/step_frames` Stage Breakdown

- **Wall time**: `0.148 s` | **Init**: `9.712 ms` | **Effective FPS**: `810.13` | **Rendered/Decoded**: `120/120`

| Stage | Count | Total (ms) | Mean (ms) | p50 (ms) | p95 (ms) | p99 (ms) | Max (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `advance` | 120 | 148.095 | 1.234 | 1.208 | 1.545 | 2.045 | 2.858 |
| `video_demux` | 120 | 3.029 | 0.025 | 0.023 | 0.049 | 0.097 | 0.129 |
| `video_decode` | 120 | 2.163 | 0.018 | 0.016 | 0.031 | 0.048 | 0.067 |
| `video_render` | 120 | 142.452 | 1.187 | 1.186 | 1.515 | 2.045 | 2.781 |
| `frame_interval` | 119 | 146.576 | 1.232 | 1.206 | 1.544 | 2.047 | 2.860 |
| `sink.upload` | 120 | 77.268 | 0.644 | 0.622 | 0.780 | 1.285 | 1.435 |
| `sink.present` | 120 | 65.129 | 0.543 | 0.520 | 0.739 | 1.022 | 1.344 |
