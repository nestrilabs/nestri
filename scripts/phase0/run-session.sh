#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
secs="${1:-60}"
mkdir -p target/phase0

test -s target/phase0/ticket.txt || { echo "no ticket; start the hub first" >&2; exit 1; }
if [ -f target/phase0/nescope.pid ]; then
  kill -0 "$(cat target/phase0/nescope.pid)" 2>/dev/null || { echo "nescope is not running" >&2; exit 1; }
fi
bash scripts/phase0/start-audio.sh

rm -f target/phase0/session.jsonl
hub_lines_before=$(wc -l <target/phase0/neshub.log)

NESVIDEO_SESSION_RECORD="$PWD/target/phase0/session.jsonl" \
  /mnt/INSTANCES/DEV/nescore/nescore/target/release/nesvideo \
  --ticket "$(cat target/phase0/ticket.txt)" \
  --bitrate 8000 --codec h264 --output-size 1920x1080 \
  >target/phase0/client.log 2>&1 &
pid=$!
sleep "$secs"
kill -INT "$pid" 2>/dev/null || true
for _ in $(seq 1 50); do
  kill -0 "$pid" 2>/dev/null || break
  sleep 0.1
done
kill -TERM "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true

grep -q 'audio out' target/phase0/client.log || { echo "no audio device line in client log" >&2; tail -40 target/phase0/client.log >&2; exit 1; }
tail -n "+$((hub_lines_before + 1))" target/phase0/neshub.log >target/phase0/session-hub.log
for c in video audio input control; do
  grep -q "client connected.*$c" target/phase0/session-hub.log || { echo "carrier $c never connected" >&2; exit 1; }
done
test -s target/phase0/session.jsonl || { echo "no session record" >&2; exit 1; }
python3 - <<'PY'
import json, sys
rows = [json.loads(l) for l in open("target/phase0/session.jsonl") if l.strip()]
if not rows:
    print("no samples", file=sys.stderr); sys.exit(1)
if max(r.get("video_frames", 0) for r in rows) <= 1:
    print("no video frames in session record", file=sys.stderr); sys.exit(1)
if max(r.get("audio_ms_per_s", 0) for r in rows) <= 100:
    print("no audio in session record", file=sys.stderr); sys.exit(1)
PY
echo "session ok: $(wc -l < target/phase0/session.jsonl) second(s) recorded"
