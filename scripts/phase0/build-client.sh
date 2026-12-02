#!/usr/bin/env bash
set -euo pipefail
cd /mnt/INSTANCES/DEV/nescore/nescore
head=$(git rev-parse HEAD)
case "$head" in
  98e0d4d*) ;;
  *) echo "nescore HEAD is $head, expected 98e0d4d"; exit 1 ;;
esac
cargo build --release -p nesvideo
test -x target/release/nesvideo
target/release/nesvideo --help >/dev/null
echo "client build ok"
