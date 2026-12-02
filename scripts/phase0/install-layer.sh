#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
lib="$PWD/target/release/libnescapture_layer.so"
test -f "$lib" || { echo "build first: $lib missing"; exit 1; }
dir="$HOME/.local/share/vulkan/implicit_layer.d"
mkdir -p "$dir"
out="$dir/VK_LAYER_nescapture.json"
python3 - "$lib" "$out" <<'PY'
import json, sys
lib, out = sys.argv[1], sys.argv[2]
with open("apps/nescapture/manifest/VK_LAYER_nescapture.json") as f:
    manifest = json.load(f)
manifest["layer"]["library_path"] = lib
with open(out, "w") as f:
    json.dump(manifest, f, indent=2)
    f.write("\n")
PY
python3 -m json.tool "$out" >/dev/null
echo "layer manifest: $out"
