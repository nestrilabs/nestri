#!/usr/bin/env bash
# What this machine can actually do before Phase 0 starts.
# Every line is key=value. Required capabilities exit non-zero when missing.
set -euo pipefail
cd "$(dirname "$0")/../.."
mkdir -p target/phase0

fail=0
say() { printf '%s=%s\n' "$1" "$2"; }
require() {
  if [ -z "$2" ] || [ "$2" = "missing" ] || [ "$2" = "no" ]; then
    printf 'FAIL %s\n' "$1" >&2
    fail=1
  fi
}

rustc_version="$(rustc --version 2>/dev/null | awk '{print $2}')"
cargo_version="$(cargo --version 2>/dev/null | awk '{print $2}')"
say rustc "${rustc_version:-missing}"
say cargo "${cargo_version:-missing}"

# One capture, read many times: `vulkaninfo | grep -q` under pipefail fails on
# the producer's SIGPIPE, which reads as "extension missing".
vulkaninfo >target/phase0/vulkaninfo.txt 2>/dev/null || true
vulkan_api="$(awk -F': ' '/Vulkan Instance Version/{print $2; exit}' target/phase0/vulkaninfo.txt)"
gpu="$(awk -F'= ' '/deviceName/{print $2; exit}' target/phase0/vulkaninfo.txt)"
say vulkan_api "${vulkan_api:-missing}"
say gpu "${gpu:-missing}"

has_ext() { grep -q "VK_KHR_video_$1_$2" target/phase0/vulkaninfo.txt; }
ext_state() { if has_ext "$1" "$2"; then echo yes; else echo no; fi; }

encode_h264="$(ext_state encode h264)"
encode_h265="$(ext_state encode h265)"
decode_h264="$(ext_state decode h264)"
decode_h265="$(ext_state decode h265)"
say encode_h264 "$encode_h264"
say encode_h265 "$encode_h265"
say decode_h264 "$decode_h264"
say decode_h265 "$decode_h265"

render_node="$(find /dev/dri -maxdepth 1 -name 'renderD*' -print -quit 2>/dev/null || true)"
say render_node "${render_node:-missing}"

pactl info >target/phase0/pactl.txt 2>/dev/null || true
if grep -qi pipewire target/phase0/pactl.txt || pw-cli info 0 >/dev/null 2>&1; then
  pipewire=yes
else
  pipewire=no
fi
say pipewire "$pipewire"

game=/mnt/GAMES/CONTROLResonant/CONTROLResonant.exe
say game "$(test -x "$game" && echo "$game" || echo missing)"

proton="$(find "$HOME/.local/share/Steam/compatibilitytools.d" -maxdepth 3 -type f -name proton -print -quit 2>/dev/null || true)"
say proton "${proton:-missing}"

umu="$(umu-run --version 2>/dev/null | sed -n '1p' || true)"
say umu_run "${umu:-missing}"

require encode_h264 "$encode_h264"
require render_node "${render_node:-missing}"
require pipewire "$pipewire"
require game "$(test -x "$game" && echo "$game" || echo missing)"
require proton "${proton:-missing}"
require umu_run "${umu:-missing}"

exit "$fail"
