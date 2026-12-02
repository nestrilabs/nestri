#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
mkdir -p target/phase0

if [ -f target/phase0/neswire.pid ] && kill -0 "$(cat target/phase0/neswire.pid)" 2>/dev/null; then
  echo "neswire already running (pid $(cat target/phase0/neswire.pid))"
  exit 0
fi

NO_COLOR=1 RUST_LOG="${RUST_LOG:-info}" target/release/neswire \
  --ipc-path /tmp/nestri-audio.sock \
  --channels 2 --packet-duration-ms 5 --bitrate-per-channel 64 \
  >target/phase0/neswire.log 2>&1 &
pid=$!
echo "$pid" >target/phase0/neswire.pid

for _ in $(seq 1 50); do
  if grep -q 'pipewire init ok' target/phase0/neswire.log 2>/dev/null; then
    echo "neswire pid $pid"
    exit 0
  fi
  if ! kill -0 "$pid" 2>/dev/null; then
    break
  fi
  sleep 0.1
done

echo "neswire did not reach PipeWire" >&2
tail -30 target/phase0/neswire.log >&2
exit 1
