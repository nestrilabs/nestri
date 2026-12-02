#!/usr/bin/env python3
"""Summarise a nesvideo session record into a Markdown table."""
import json
import statistics
import sys


def pct(values, q):
    if not values:
        return 0.0
    values = sorted(values)
    if len(values) == 1:
        return float(values[0])
    pos = q * (len(values) - 1)
    lo = int(pos)
    hi = min(lo + 1, len(values) - 1)
    frac = pos - lo
    return float(values[lo]) * (1 - frac) + float(values[hi]) * frac


def main(path):
    rows = [json.loads(line) for line in open(path) if line.strip()]
    if not rows:
        print("no samples", file=sys.stderr)
        return 1

    def series(key):
        return [float(r.get(key, 0) or 0) for r in rows]

    def fmt(v):
        return f"{v:.2f}" if abs(v) < 10 else f"{v:.1f}"

    print("| metric | p50 | p95 | max |")
    print("|---|---:|---:|---:|")
    for key in [
        "video_frames",
        "audio_ms_per_s",
        "arrival_p95_ms",
        "render_work_p95_ms",
        "render_interval_p95_ms",
        "render_refresh_ms",
        "hub_encode_ms",
        "hub_encode_fps",
    ]:
        values = series(key)
        print(f"| `{key}` | {fmt(pct(values, 0.50))} | {fmt(pct(values, 0.95))} | {fmt(max(values))} |")

    print()
    print("| counter | total |")
    print("|---|---:|")
    for key in [
        "video_dropped",
        "video_incomplete",
        "video_never_arrived",
        "video_skipped",
        "audio_concealed",
        "audio_dropped",
    ]:
        print(f"| `{key}` | {fmt(sum(series(key)))} |")

    duration = sum(float(r.get("dt", 0) or 0) for r in rows)
    print()
    print(f"samples={len(rows)} duration={duration:.1f}s")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1] if len(sys.argv) > 1 else "target/phase0/session.jsonl"))
