#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
mkdir -p target/phase0

if [ -f target/phase0/neshub.pid ] && kill -0 "$(cat target/phase0/neshub.pid)" 2>/dev/null; then
  if [ ! -s target/phase0/ticket.txt ]; then
    echo "hub is running but target/phase0/ticket.txt is missing" >&2
    exit 1
  fi
  echo "hub already running (pid $(cat target/phase0/neshub.pid))"
  exit 0
fi

rm -f /tmp/nestri-video.sock /tmp/nestri-audio.sock /tmp/nestri-input.sock \
      /tmp/nestri-stats.sock /tmp/nestri-ticket.sock /tmp/nestri-gamepad.sock \
      /tmp/nestri-screenshot.sock

NO_COLOR=1 target/release/neshub --relay none --max-bitrate-kbps 12000 >target/phase0/neshub.log 2>&1 &
pid=$!
echo "$pid" >target/phase0/neshub.pid

for _ in $(seq 1 100); do
  if grep -q 'nestri:' target/phase0/neshub.log 2>/dev/null; then
    break
  fi
  if ! kill -0 "$pid" 2>/dev/null; then
    echo "neshub died before printing a ticket" >&2
    tail -40 target/phase0/neshub.log >&2 || true
    exit 1
  fi
  sleep 0.1
done

ticket="$(grep -m1 -oE 'nestri:[A-Za-z0-9_-]+' target/phase0/neshub.log || true)"
test -n "$ticket" || { echo "no ticket in neshub log" >&2; tail -40 target/phase0/neshub.log >&2; exit 1; }
printf '%s\n' "$ticket" >target/phase0/ticket.txt

for s in video audio input stats ticket; do
  test -S "/tmp/nestri-$s.sock" || { echo "missing /tmp/nestri-$s.sock" >&2; exit 1; }
done

echo "hub pid $pid"
echo "ticket $ticket"
