#!/usr/bin/env bash
#
# Run every arm of a prepared corpus and print one table.
#
#   ./measure.sh ~/nestri-corpus/corpus-cp2077 cp2077 [rates...]
#
# Needs a display and a GPU: the reconstruction arms go through nesvideo, which
# owns a swapchain and presents. The reference and the direct arm are ffmpeg and
# nescompare only.
#
# Each arm is one row, and the rows are the comparison:
#
#   1080p direct        what we send today. The control.
#   720p  reconstructed what 0037 proposes: render less, reconstruct at the client.
#   720p  bilinear      the same stream upscaled by ffmpeg, with no chain at all.
#                       If our chain cannot beat this, the chain is not earning
#                       its cost and the honest answer is to ship the blit.
#
# The DOWNSCALED arms come from the 1080p master rather than a native render, so
# they are antialiased in a way a real 720p frame is not. They are not the
# pipeline. They exist because the native arm comes from a *different recording*
# and carries whatever sub-frame phase difference survives alignment, plus the
# game's own LOD differences: native against downscaled is how large that is.

set -euo pipefail

DIR=${1:?usage: measure.sh <corpus-dir> <title> [rates...]}
TITLE=${2:?}
shift 2
RATES=("${@:-5M}")

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
# Release: a 600-frame dump through a debug build is minutes of pointless waiting,
# and a stale debug binary has already cost us one wrong conclusion.
NESVIDEO="$ROOT/target/release/nesvideo"
[ -x "$NESVIDEO" ] || NESVIDEO="$ROOT/target/debug/nesvideo"
NESCOMPARE="$ROOT/target/release/nescompare"
MASTER="$DIR/${TITLE}_1080p_master.mkv"
# Not /tmp: a dump of 600 frames at 1080p is 3.7 GB and /tmp is usually small.
WORK=$(mktemp -d -p "${NESVIDEO_WORK:-$HOME}")
LOGS="${NESVIDEO_LOGS:-$PWD/measure-logs-$TITLE}"
mkdir -p "$LOGS"
trap 'cp "$WORK"/*.log "$LOGS"/ 2>/dev/null; rm -rf "$WORK"' EXIT

[ -x "$NESVIDEO" ]   || { echo "build first: cargo build -p nesvideo" >&2; exit 1; }
[ -x "$NESCOMPARE" ] || { echo "build first: cargo build --release -p nesvideo --bin nescompare" >&2; exit 1; }
[ -f "$MASTER" ]     || { echo "no master at $MASTER" >&2; exit 1; }

# Pull the two summary lines out of a nescompare run: worst, p5, p50, mean.
row() {
  local label=$1; shift
  local out
  out=$("$NESCOMPARE" "$@" 2>"$WORK/nescompare.err") || {
    printf '  %-34s FAILED (%s)\n' "$label" "$(tail -1 "$WORK/nescompare.err" | cut -c1-40)"
    return
  }
  local psnr ssim
  psnr=$(printf '%s\n' "$out" | awk '/PSNR luma/ {print $4, $5, $6, $7}')
  ssim=$(printf '%s\n' "$out" | awk '/SSIM luma/ {print $3, $4, $5, $6}')
  printf '  %-34s %-31s %s\n' "$label" "${psnr:-—}" "${ssim:-—}"
}

echo "corpus: $DIR"
echo "master: $(basename "$MASTER")"
echo
printf '  %-34s %-31s %s\n' "" "PSNR luma (dB)" "SSIM luma"
printf '  %-34s %-31s %s\n' "arm" "worst    p5      p50     mean" "worst    p5      p50     mean"
printf '  %s\n' "$(printf '─%.0s' {1..100})"

for rate in "${RATES[@]}"; do
  # The control: 1080p sent as-is, decoded, no reconstruction. ffmpeg rather
  # than nesvideo deliberately — our own decode agrees with ffmpeg's to 51 dB,
  # and using a neutral decoder keeps the control free of anything of ours.
  row "1080p direct @$rate" \
      --reference "$MASTER" --distorted "$DIR/${TITLE}_1080p_${rate}.h264"

  for arm in 720p 720pDOWNSCALED 540pDOWNSCALED; do
    src="$DIR/${TITLE}_${arm}_${rate}.h264"
    [ -f "$src" ] || continue

    # Reconstructed: the whole point.
    dump="$WORK/dump"
    rm -rf "$dump"
    "$NESVIDEO" --from-file "$src" --file-fps 0 --output-size 1920x1080 \
                --passes deblock,easu,cas --dump-frames "$dump" \
                >"$WORK/${TITLE}_${arm}_${rate}.log" 2>&1 || true
    row "$arm reconstructed @$rate" --reference "$MASTER" --distorted "$dump"
    rm -rf "$dump"

    # Bilinear: the same bits, upscaled by a filter that costs nothing to write.
    # Written to a lossless intermediate rather than piped, because the upscale
    # is the treatment under test and nescompare deliberately refuses to resample
    # anything itself — a tool that quietly resizes one side to match the other
    # is measuring its own resampler.
    ffmpeg -y -v error -i "$src" -vf scale=1920:1080:flags=bilinear \
           -c:v libx264 -qp 0 -preset ultrafast -pix_fmt yuv420p \
           -color_range tv -colorspace bt709 "$WORK/bilinear.mkv"
    row "$arm bilinear @$rate" --reference "$MASTER" --distorted "$WORK/bilinear.mkv"
    rm -f "$WORK/bilinear.mkv"
  done
  echo
done
