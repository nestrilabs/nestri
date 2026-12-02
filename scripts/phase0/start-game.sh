#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
# shellcheck disable=SC1091
source scripts/phase0/game.env
mkdir -p target/phase0

if [ -f target/phase0/nescope.pid ] && kill -0 "$(cat target/phase0/nescope.pid)" 2>/dev/null; then
  echo "nescope already running (pid $(cat target/phase0/nescope.pid))"
  exit 0
fi

NO_COLOR=1 target/release/nescope \
  --width 1920 --height 1080 --fps 60 \
  --render-device /dev/dri/renderD128 \
  -- /bin/bash scripts/phase0/run-control.sh \
  >target/phase0/nescope.log 2>&1 &
pid=$!
echo "$pid" >target/phase0/nescope.pid

ready=0
for _ in $(seq 1 1200); do
  if grep -q 'Wayland socket:' target/phase0/nescope.log 2>/dev/null \
     && grep -q 'vkCreateDevice OK' target/phase0/nescope.log 2>/dev/null \
     && grep -q 'pipeline ready' target/phase0/nescope.log 2>/dev/null; then
    ready=1
    break
  fi
  if ! kill -0 "$pid" 2>/dev/null; then
    echo "nescope died before the game started" >&2
    tail -40 target/phase0/nescope.log >&2 || true
    exit 1
  fi
  sleep 0.1
done

if [ "$ready" -ne 1 ]; then
  echo "timed out waiting for nescope and Control Resonant" >&2
  tail -60 target/phase0/nescope.log >&2 || true
  exit 1
fi

echo "nescope pid $pid"
