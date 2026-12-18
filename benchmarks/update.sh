#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BENCH_DIR="$ROOT/benchmarks"
LATEST_JSON="$BENCH_DIR/latest.json"
LATEST_MD="$BENCH_DIR/latest.md"
HISTORY_JSONL="$BENCH_DIR/history.jsonl"

mkdir -p "$BENCH_DIR"

CARGO_FLAGS=(--offline)
if [[ "${VCM_BENCH_ONLINE:-0}" == "1" ]]; then
    CARGO_FLAGS=()
fi

TMP_JSON="$(mktemp)"
trap 'rm -f "$TMP_JSON"' EXIT

(
    cd "$ROOT"
    cargo bench "${CARGO_FLAGS[@]}" --bench vcm_bench -- --json "$@" >"$TMP_JSON"
)

python3 - "$ROOT" "$TMP_JSON" "$LATEST_JSON" "$LATEST_MD" "$HISTORY_JSONL" <<'PY'
import datetime as dt
import json
import os
import subprocess
import sys

root, tmp_json_path, latest_json_path, latest_md_path, history_path = sys.argv[1:6]


def run_cmd(args):
    try:
        return subprocess.check_output(args, cwd=root, stderr=subprocess.DEVNULL, text=True).strip()
    except Exception:
        return ""


with open(tmp_json_path, "r", encoding="utf-8") as f:
    raw = json.load(f)

prev_means = {}
prev_resources = {}
if os.path.exists(latest_json_path):
    try:
        with open(latest_json_path, "r", encoding="utf-8") as f:
            prev = json.load(f)
        for item in prev.get("benchmarks", []):
            prev_means[item["name"]] = item.get("mean_ms")
        for item in prev.get("resource_usage", []):
            prev_resources[item["name"]] = item
    except Exception:
        prev_means = {}
        prev_resources = {}

git_commit = run_cmd(["git", "rev-parse", "--short", "HEAD"]) or "uncommitted"
git_branch = run_cmd(["git", "rev-parse", "--abbrev-ref", "HEAD"]) or "unknown"
status_out = run_cmd(["git", "status", "--porcelain"])
dirty = any(
    not line[3:].startswith("benchmarks/latest.") and line[3:] != "benchmarks/history.jsonl"
    for line in status_out.splitlines()
    if len(line) > 3
)

now_utc = dt.datetime.now(dt.timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")
rustc_ver = run_cmd(["rustc", "--version"]) or "unknown"

snapshot = {
    "updated_at": now_utc,
    "git_commit": git_commit,
    "git_branch": git_branch,
    "dirty": dirty,
    "rustc": rustc_ver,
    "clip": raw.get("clip", ""),
    "benchmarks": raw.get("benchmarks", []),
    "resource_usage": raw.get("resource_usage", []),
}
if "step_perf_metrics" in raw:
    snapshot["step_perf_metrics"] = raw["step_perf_metrics"]

with open(latest_json_path, "w", encoding="utf-8") as f:
    json.dump(snapshot, f, indent=2)
    f.write("\n")

lines = [
    "# Latest Benchmark Results",
    "",
    f"- **Updated**: `{now_utc}`",
    f"- **Commit**: `{git_commit}` (`{git_branch}`{', dirty' if dirty else ''})",
    f"- **Toolchain**: `{rustc_ver}`",
    f"- **Clip**: `{snapshot['clip']}`",
    "",
    "| Benchmark | Samples | Mean (ms) | p50 (ms) | p95 (ms) | Max (ms) | Throughput | Δ vs prev | Notes |",
    "| --- | ---: | ---: | ---: | ---: | ---: | --- | ---: | --- |",
]

for b in snapshot["benchmarks"]:
    name = b["name"]
    mean_ms = b["mean_ms"]
    prev = prev_means.get(name)
    if prev and prev > 0:
        pct = ((mean_ms - prev) / prev) * 100.0
        delta = f"{pct:+.1f}%"
    else:
        delta = "—"
    notes = b.get("notes", "").replace("|", "\\|")
    throughput = b.get("throughput", "").replace("|", "\\|")
    lines.append(
        f"| `{name}` | {b['samples']} | {mean_ms:.3f} | {b['p50_ms']:.3f} | {b['p95_ms']:.3f} | {b['max_ms']:.3f} | {throughput} | {delta} | {notes} |"
    )

res_rows = snapshot.get("resource_usage", [])
if res_rows:
    lines.extend([
        "",
        "## Resource Usage (Isolated Child Process)",
        "",
        "| Benchmark | Frames | Wall (ms) | CPU % | User (ms) | Sys (ms) | Peak RSS (MiB) | RSS Delta (MiB) | Threads | Ctx Sw (vol/invol) | Δ Peak RSS | Notes |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |",
    ])
    for r in res_rows:
        name = r["name"]
        prev_r = prev_resources.get(name)
        if prev_r and prev_r.get("peak_rss_mib", 0) > 0:
            pct = ((r["peak_rss_mib"] - prev_r["peak_rss_mib"]) / prev_r["peak_rss_mib"]) * 100.0
            delta_rss = f"{pct:+.1f}%"
        else:
            delta_rss = "—"
        notes = r.get("notes", "").replace("|", "\\|")
        lines.append(
            f"| `{name}` | {r['frames']} | {r['wall_ms']:.1f} | {r['cpu_percent']:.1f}% | {r['user_cpu_ms']:.2f} | {r['sys_cpu_ms']:.2f} | {r['peak_rss_mib']:.2f} | {r['rss_delta_mib']:+.2f} | {r['threads']} | {r['voluntary_ctxt_switches']}/{r['involuntary_ctxt_switches']} | {delta_rss} | {notes} |"
        )

step = snapshot.get("step_perf_metrics")
if step:
    lines.extend([
        "",
        "## `renderer/step_frames` Stage Breakdown",
        "",
        f"- **Wall time**: `{step['wall_time_s']:.3f} s` | **Init**: `{step['init_time_ms']:.3f} ms` | **Effective FPS**: `{step['effective_fps']:.2f}` | **Rendered/Decoded**: `{step['rendered_frames']}/{step['decoded_frames']}`",
        "",
        "| Stage | Count | Total (ms) | Mean (ms) | p50 (ms) | p95 (ms) | p99 (ms) | Max (ms) |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ])
    for stage_name, st in step.get("stages", {}).items():
        if st.get("count", 0) == 0:
            continue
        lines.append(
            f"| `{stage_name}` | {st['count']} | {st['total_ms']:.3f} | {st['mean_ms']:.3f} | {st['p50_ms']:.3f} | {st['p95_ms']:.3f} | {st['p99_ms']:.3f} | {st['max_ms']:.3f} |"
        )
    sink = step.get("video_sink")
    if sink:
        for sub in ("convert", "upload", "present", "readback"):
            st = sink.get(sub, {})
            if st.get("count", 0) == 0:
                continue
            lines.append(
                f"| `sink.{sub}` | {st['count']} | {st['total_ms']:.3f} | {st['mean_ms']:.3f} | {st['p50_ms']:.3f} | {st['p95_ms']:.3f} | {st['p99_ms']:.3f} | {st['max_ms']:.3f} |"
            )

lines.append("")
with open(latest_md_path, "w", encoding="utf-8") as f:
    f.write("\n".join(lines))

history_entry = {
    "updated_at": now_utc,
    "git_commit": git_commit,
    "git_branch": git_branch,
    "dirty": dirty,
    "clip": snapshot["clip"],
    "benchmarks": {
        b["name"]: {
            "mean_ms": round(b["mean_ms"], 6),
            "p50_ms": round(b["p50_ms"], 6),
            "p95_ms": round(b["p95_ms"], 6),
            "throughput": b.get("throughput", ""),
        }
        for b in snapshot["benchmarks"]
    },
    "resource_usage": {
        r["name"]: {
            "cpu_percent": round(r["cpu_percent"], 3),
            "peak_rss_mib": round(r["peak_rss_mib"], 3),
            "rss_delta_mib": round(r["rss_delta_mib"], 3),
            "threads": r["threads"],
        }
        for r in snapshot.get("resource_usage", [])
    },
}

append_history = True
if os.path.exists(history_path):
    try:
        with open(history_path, "r", encoding="utf-8") as f:
            last_line = ""
            for line in f:
                if line.strip():
                    last_line = line
            if last_line:
                last_obj = json.loads(last_line)
                if (
                    not dirty
                    and not last_obj.get("dirty")
                    and last_obj.get("git_commit") == git_commit
                    and last_obj.get("benchmarks") == history_entry["benchmarks"]
                ):
                    append_history = False
    except Exception:
        pass

if append_history:
    with open(history_path, "a", encoding="utf-8") as f:
        f.write(json.dumps(history_entry, separators=(",", ":")) + "\n")
PY
