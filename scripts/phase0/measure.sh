#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
mkdir -p target/phase0

rm -f target/phase0/session.jsonl
bash scripts/phase0/run-session.sh 60

python3 scripts/phase0/summarize.py target/phase0/session.jsonl >target/phase0/baseline-table.md
samples="$(python3 - <<'PY'
import json
rows=[json.loads(l) for l in open("target/phase0/session.jsonl") if l.strip()]
print(len(rows))
PY
)"
if [ "$samples" -lt 30 ]; then
  echo "only $samples samples; need at least 30" >&2
  exit 1
fi
echo "baseline table: target/phase0/baseline-table.md ($samples samples)"
