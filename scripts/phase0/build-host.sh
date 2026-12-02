#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
cargo build --release -p nescope -p neshub -p neswire -p nescapture
for f in target/release/nescope target/release/neshub target/release/neswire target/release/libnescapture_layer.so; do
  test -x "$f" || { echo "missing $f"; exit 1; }
done
echo "host build ok"
