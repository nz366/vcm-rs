# Benchmarks

Local benchmark snapshots and updater for `vcm-rs`.

## Files

- [`latest.md`](latest.md): Human-readable summary of the latest benchmark run, including deltas against the previous snapshot and per-stage `VCMRenderer` timings.
- [`latest.json`](latest.json): Machine-readable snapshot of the latest benchmark run.
- [`history.jsonl`](history.jsonl): Append-only JSON Lines log of recorded benchmark runs.
- [`update.sh`](update.sh): Runs `vcm_bench` and updates `latest.md`, `latest.json`, and `history.jsonl`.

## Usage

Run the benchmarks without updating snapshot files:

```sh
just bench
# or filter:
just bench decode
```

Run the benchmarks and update `benchmarks/latest.{md,json}` and `benchmarks/history.jsonl`:

```sh
just bench-update
# or directly:
./benchmarks/update.sh
```

Set `VCM_BENCH_CLIP=/path/to/clip.mp4` to benchmark against a specific media file instead of the synthetic 1280x720@60 H.264/AAC clip generated via `ffmpeg`.
