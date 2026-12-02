#!/usr/bin/env bash
#
# Turn a pair of untrimmed OBS recordings into the small, aligned artifact the
# measurement needs. Runs where the recordings are: CPU only, no GPU, no display,
# no Rust. Needs ffmpeg, ffprobe, python3 with numpy, and align.py beside it.
#
#   ./prepare-corpus.sh cp2077 ~/OBS-RECS/cp2077_1080p60.mkv ~/OBS-RECS/cp2077_720p60.mkv
#
# Why this exists rather than "send us the files": the masters are ~12 GB and
# ~99% of them is not needed. What is needed is a few hundred frames of the
# 1080p master, byte-for-byte, and the matching 720p frames encoded the way a
# host would send them. That is about a tenth of the size.
#
# It refuses to produce anything if the two runs are not frame-locked. A corpus
# that is misaligned by a constant produces a uniform quality penalty that reads
# exactly like a worse reconstruction filter — we have already been fooled by
# that once, and no downstream check catches it.

set -euo pipefail

TITLE=${1:?usage: prepare-corpus.sh <title> <1080p.mkv> <720p.mkv> [frames] [start]}
REF=${2:?}
LOW=${3:?}
FRAMES=${4:-600}          # 10 seconds at 60 fps
START=${5:-auto}          # frame index in the *aligned* timeline, or "auto"

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT="corpus-$TITLE"
mkdir -p "$OUT"

say() { printf '\n\033[1m== %s\033[0m\n' "$*"; }

say "what ffprobe says these files are"
for f in "$REF" "$LOW"; do
  printf '%s\n' "$f"
  ffprobe -v error -select_streams v:0 \
    -show_entries stream=width,height,r_frame_rate,nb_frames,pix_fmt,color_range,color_space \
    -of default=nw=1 "$f" | sed 's/^/    /'
done
echo
echo "    color_range/color_space 'unknown' is fine and expected — we tag the"
echo "    streams we produce explicitly, so nothing downstream has to guess."

say "are the two runs frame-locked?"
# Exits non-zero on drift, ambiguity or no match. set -e stops us here, which is
# the point: there is nothing worth producing from unaligned runs.
python3 "$HERE/align.py" "$REF" "$LOW" | tee "$OUT/alignment.txt"

OFF=$(grep -oP 'offset\s+\K[+-]?\d+' "$OUT/alignment.txt" | head -1)
OVERLAP=$(grep -oP 'overlap\s+\K\d+' "$OUT/alignment.txt" | head -1)
REF_SKIP=$(( OFF > 0 ? OFF : 0 ))
LOW_SKIP=$(( OFF < 0 ? -OFF : 0 ))
echo "    offset $OFF, overlap $OVERLAP frames"

if [ "$START" = auto ]; then
  say "picking the busiest window (hardest content for an encoder)"
  START=$(python3 - "$REF" "$REF_SKIP" "$OVERLAP" "$FRAMES" <<'PY'
import subprocess, sys
import numpy as np
path, skip, overlap, want = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
W, H = 64, 36
raw = subprocess.run(
    ["ffmpeg", "-v", "error", "-i", path, "-vf", f"scale={W}:{H}", "-pix_fmt", "gray",
     "-f", "rawvideo", "-"], capture_output=True, check=True).stdout
n = len(raw) // (W * H)
a = np.frombuffer(raw[: n * W * H], dtype=np.uint8).reshape(n, W * H).astype(np.float32)
a = a[skip : skip + overlap]
if len(a) <= want:
    print(0); raise SystemExit
# Mean absolute frame-to-frame change: motion and detail, which is what costs bits.
d = np.abs(np.diff(a, axis=0)).mean(axis=1)
c = np.concatenate([[0], np.cumsum(d)])
best = max(range(len(a) - want), key=lambda s: c[s + want] - c[s])
print(best)
PY
)
  echo "    starting at aligned frame $START"
fi

REF_ABS=$(( REF_SKIP + START ))

say "re-fitting the offset on the window we are about to cut"
# The global fit is an average over the whole run; the cut uses one window of it,
# and those can disagree by a frame. OBS samples each recording on its own 60 Hz
# clock, so two runs are generally a *fraction* of a frame out of phase: the true
# offset is 15.4, and whether a given stretch rounds to 15 or 16 depends on the
# stretch. Fitting globally and cutting locally is how the post-cut check ends up
# one frame out.
python3 "$HERE/align.py" "$REF" "$LOW" --window "$REF_ABS:$FRAMES" --near "$OFF" \
  | tee "$OUT/refine.txt" | sed 's/^/    /'
OFF2=$(grep -oP 'refined offset\s+\K[+-]?\d+' "$OUT/refine.txt")
LOW_ABS=$(( REF_ABS - OFF2 ))
if [ "$LOW_ABS" -lt 0 ]; then
  echo "the refined offset puts the window before the start of $LOW — pass a later start" >&2
  exit 1
fi
echo "    cutting reference from frame $REF_ABS, this run from frame $LOW_ABS"

say "cutting $FRAMES frames from each run, losslessly"
# -qp 0 in yuv420p is lossless in the colour format the pipeline uses. The
# explicit colour tags are the point of this step as much as the trim: an
# untagged stream makes every consumer guess, and guessing wrong costs ~10 dB.
cut() {
  local src=$1 from=$2 out=$3
  ffmpeg -y -v error -i "$src" \
    -vf "select=between(n\,$from\,$((from + FRAMES - 1))),setpts=N/60/TB" \
    -an -c:v libx264 -preset veryfast -qp 0 -g 1 \
    -pix_fmt yuv420p -color_range tv -colorspace bt709 \
    -color_primaries bt709 -color_trc bt709 \
    "$out"
}
cut "$REF" "$REF_ABS" "$OUT/${TITLE}_1080p_master.mkv"
cut "$LOW" "$LOW_ABS" "$OUT/${TITLE}_720p_master.mkv"

say "encoding the arms a host would actually send"
# -bf 0 is not optional: the client's decode path emits frames in decode order
# and does not reorder to presentation order, so B-frames scramble the corpus.
# It is also what a low-latency encoder emits, so this is the faithful setting.
encode() {
  local src=$1 scale=$2 rate=$3 out=$4
  ffmpeg -y -v error -i "$src" ${scale:+-vf "scale=$scale"} \
    -c:v libx264 -preset medium -bf 0 -g 60 -b:v "$rate" -maxrate "$rate" \
    -bufsize "$rate" -pix_fmt yuv420p \
    -color_range tv -colorspace bt709 -color_primaries bt709 -color_trc bt709 \
    -bsf:v h264_mp4toannexb -f h264 "$out"
}
for rate in 3M 5M 8M; do
  # The real arms: what a host renders natively and sends.
  encode "$OUT/${TITLE}_720p_master.mkv"  ""         "$rate" "$OUT/${TITLE}_720p_${rate}.h264"
  encode "$OUT/${TITLE}_1080p_master.mkv" ""         "$rate" "$OUT/${TITLE}_1080p_${rate}.h264"
  # Controls, downscaled from the 1080p master. These are NOT what the game would
  # render at that resolution — the downscale antialiases them, so they flatter
  # reconstruction, and they are never reported as the pipeline. They earn their
  # place by being free of the two errors the native 720p arm cannot avoid: it
  # comes from a different recording, so it carries whatever sub-frame phase
  # difference survives alignment, plus the game's own LOD and post-processing
  # differences at that resolution. Native 720p against downscaled 720p measures
  # how large that is instead of assuming it is small.
  encode "$OUT/${TITLE}_1080p_master.mkv" "1280:720" "$rate" "$OUT/${TITLE}_720pDOWNSCALED_${rate}.h264"
  encode "$OUT/${TITLE}_1080p_master.mkv" "960:540"  "$rate" "$OUT/${TITLE}_540pDOWNSCALED_${rate}.h264"
done

say "proving the output — the two cut masters must now be aligned at zero"
# The script's own acceptance test. If the trim arithmetic were wrong this is
# where it shows, on this machine, before anything is sent anywhere.
python3 "$HERE/align.py" "$OUT/${TITLE}_1080p_master.mkv" "$OUT/${TITLE}_720p_master.mkv" \
  | tee "$OUT/alignment-after-cut.txt" | sed 's/^/    /'
grep -q 'offset  *+0 frames' "$OUT/alignment-after-cut.txt" || {
  echo "the cut masters are not aligned at offset 0 — do not send this, tell us" >&2
  exit 1
}

say "checksums and sizes"
( cd "$OUT" && sha256sum ./* > SHA256SUMS && ls -la )
du -sh "$OUT"

cat <<TXT

If the link is fast, send the whole $OUT/ directory.

If it is not, the 1080p master and the .h264 arms are all that is needed:

    rsync -a --exclude '*_720p_master.mkv' $OUT/ you@here:somewhere/

The 720p master is the largest thing here after the reference and nothing
downstream reads it — every 720p arm was already encoded from it. It is kept
locally so a rung can be re-encoded at a new bitrate without re-cutting.

Keep the original recordings until we confirm the numbers — if the window turns
out to be a bad choice, re-cutting from them is a minute and re-recording is an
evening.
TXT
