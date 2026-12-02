#!/usr/bin/env python3
"""Find the frame offset between two recordings of the same deterministic scene.

A corpus recorded by hand is never trimmed to the same start frame, and it does
not have to be. The runs only have to be *frame-locked*: recorded on the same
wall-clock grid over the same time-driven animation, so that run A's frame
`n + d` and run B's frame `n` are the same moment for one constant `d`.

This finds `d`, and — more importantly — decides whether a constant `d` exists
at all. If the two runs drifted apart (a fixed-*duration* benchmark with no
frame cap, a dropped capture frame, a non-deterministic scene) then no offset
aligns them, every later frame is compared against the wrong reference, and the
result is a uniform quality penalty that reads exactly like a worse filter. We
have already been fooled by that once; see
`.nestri/research/first-measurements-of-the-reconstruction-chain.md`.

Needs ffmpeg and numpy. No GPU, no display, no decode of the full resolution:
it works on 64x36 greyscale, so a 4 GB master costs a few seconds of CPU.

    ./align.py cp2077_1080p60.mkv cp2077_720p60.mkv
"""

import argparse
import subprocess
import sys

import numpy as np

# Small enough to be free, large enough that a camera flythrough's frames are
# distinguishable from their neighbours.
W, H = 64, 36


def signatures(path: str, max_frames: int | None) -> np.ndarray:
    """Every frame as a 64x36 greyscale vector, normalised per frame.

    Per-frame normalisation is what makes this comparable across resolutions and
    bitrates: it removes the brightness and contrast differences between a 1080p
    master and a 720p one, and leaves the structure, which is the thing that
    identifies *which moment* a frame is.
    """
    cmd = [
        "ffmpeg", "-v", "error", "-i", path,
        "-vf", f"scale={W}:{H}", "-pix_fmt", "gray",
        "-f", "rawvideo", "-",
    ]
    if max_frames:
        cmd[4:4] = ["-frames:v", str(max_frames)]
    raw = subprocess.run(cmd, capture_output=True, check=True).stdout
    n = len(raw) // (W * H)
    if n == 0:
        sys.exit(f"{path}: ffmpeg produced no frames")
    a = np.frombuffer(raw[: n * W * H], dtype=np.uint8).reshape(n, W * H).astype(np.float32)
    a -= a.mean(axis=1, keepdims=True)
    sd = a.std(axis=1, keepdims=True)
    # A perfectly flat frame (a fade to black) has no structure to match on.
    # Leave it at zero rather than dividing by nothing; it then contributes
    # nothing to the score instead of contributing noise.
    np.divide(a, sd, out=a, where=sd > 1e-3)
    return a


def score(a: np.ndarray, b: np.ndarray, d: int) -> tuple[float, int]:
    """Mean squared difference when b[i] is paired with a[i + d]."""
    lo = max(0, d)
    hi = min(len(a), len(b) + d)
    if hi - lo < 8:
        return float("inf"), 0
    diff = a[lo:hi] - b[lo - d : hi - d]
    return float((diff * diff).mean()), hi - lo


def basin(a: np.ndarray, b: np.ndarray, span: range, far: int) -> dict:
    """Everything needed to judge an alignment, from the shape of the score curve.

    A correct alignment is a *basin*, not a spike. At 60 fps the frames three
    either side of the true offset look almost identical to it, so they are
    supposed to score well — the earlier version of this tool compared the
    minimum against its nearest neighbour and refused a perfectly good corpus
    for it. What actually distinguishes a real match is depth: the minimum sits
    far below the level of offsets that are plainly wrong.

    Scores run 0 (identical structure) to about 2 (unrelated), because the
    per-frame signatures are normalised. Two native renders of the same scene at
    different resolutions land around 0.2 — they are genuinely different images,
    with different LOD and post-processing — so no absolute threshold works
    either. Everything below is measured against this run's own background.
    """
    scores = {d: score(a, b, d)[0] for d in span}
    finite = {d: v for d, v in scores.items() if np.isfinite(v)}
    if not finite:
        return {}
    d = min(finite, key=finite.get)
    best = finite[d]

    away = np.array([v for k, v in finite.items() if abs(k - d) >= far])
    if len(away) < 8:
        away = np.array([v for k, v in finite.items() if abs(k - d) >= max(3, far // 8)])
    bg = float(np.median(away)) if len(away) else float("inf")
    mad = float(np.median(np.abs(away - bg))) * 1.4826 if len(away) else 0.0

    return {
        "scores": finite,
        "offset": d,
        "best": best,
        "background": bg,
        # How much of the background dissimilarity aligning removes. 1.0 would be
        # a perfect match against unrelated noise; 0 means aligning changes
        # nothing, so there is nothing to align.
        "depth": (bg - best) / bg if bg > 0 else 0.0,
        # How far below the background, in robust standard deviations.
        "sigmas": (bg - best) / mad if mad > 1e-9 else float("inf"),
        # The best any *plainly different* offset achieves. If a far-away rival
        # is nearly as good, the scene repeats and the answer is a guess.
        "rival": float(away.min()) if len(away) else float("inf"),
    }


def refine(a: np.ndarray, b: np.ndarray, ref_start: int, length: int,
           near: int, radius: int = 12) -> tuple[int, list[tuple[int, float]]]:
    """The best offset for one specific window, not for the whole run.

    A global fit and a windowed fit can differ by a frame, and the windowed one
    is the one that matters: OBS samples each recording on its own 60 Hz clock,
    so two runs are generally a *fraction* of a frame out of phase. The true
    offset is 15.4, say, and whether a stretch of it rounds to 15 or 16 depends
    on the stretch. Fitting on the whole run and then cutting 600 frames of it
    is how you end up one frame out, which is what the post-cut check caught.
    """
    curve = []
    for d in range(near - radius, near + radius + 1):
        lo, hi = ref_start, ref_start + length
        j0, j1 = lo - d, hi - d
        if j0 < 0 or j1 > len(b) or hi > len(a):
            continue
        diff = a[lo:hi] - b[j0:j1]
        curve.append((d, float((diff * diff).mean())))
    if not curve:
        return near, []
    return min(curve, key=lambda kv: kv[1])[0], curve


def profile(scores: dict, d: int) -> str:
    """The score curve either side of the minimum, for a human to sanity-check."""
    out = []
    for delta in (-300, -60, -15, -5, -2, -1, 0, 1, 2, 5, 15, 60, 300):
        v = scores.get(d + delta)
        if v is not None:
            out.append(f"{delta:+d}:{v:.3f}" if delta else f"0:{v:.3f}")
    return "  ".join(out)


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("reference", help="the run others are aligned to (use the 1080p one)")
    p.add_argument("other", nargs="+", help="runs to align against it")
    p.add_argument("--max-offset", type=int, default=1200,
                   help="widest offset to consider, in frames (default 1200 = 20s at 60fps)")
    p.add_argument("--far", type=int, default=60,
                   help="offsets at least this many frames away count as plainly "
                        "wrong, and set the background level (default 60 = 1s)")
    p.add_argument("--chunks", type=int, default=10,
                   help="how many pieces to re-check the offset in (default 10)")
    p.add_argument("--frames", type=int, default=None,
                   help="only read this many frames of each input")
    p.add_argument("--window", metavar="START:LENGTH",
                   help="refine the offset using only this window of the reference, "
                        "given as absolute frame indices. Requires --near.")
    p.add_argument("--near", type=int,
                   help="the offset to refine around, from a previous full run")
    p.add_argument("--quiet", action="store_true",
                   help="print only the refined offset, for a script to read")
    args = p.parse_args()

    if bool(args.window) != (args.near is not None):
        sys.exit("--window and --near go together")

    print(f"reading {args.reference} ...", file=sys.stderr)
    a = signatures(args.reference, args.frames)
    print(f"  {len(a)} frames", file=sys.stderr)

    ok = True
    for path in args.other:
        print(f"reading {path} ...", file=sys.stderr)
        b = signatures(path, args.frames)
        print(f"  {len(b)} frames", file=sys.stderr)

        if args.window:
            start, length = (int(x) for x in args.window.split(":"))
            d, curve = refine(a, b, start, length, args.near)
            if not curve:
                sys.exit(f"window {args.window} does not fit inside both runs")
            flat = [k for k, v in curve if v < min(v for _, v in curve) * 1.02]
            if args.quiet:
                print(d)
            else:
                print(f"\n── {path}  (window {start}..{start + length})")
                print(f"   refined offset    {d:+d}   (was {args.near:+d})")
                print("   curve             "
                      + "  ".join(f"{k - d:+d}:{v:.4f}" for k, v in curve
                                  if abs(k - d) <= 4))
                if len(flat) > 1:
                    print(f"   note              offsets {flat} are within 2% of each other —")
                    print("                     the two runs are out of phase by part of a frame,")
                    print("                     so no integer offset is exactly right.")
            continue

        r = basin(a, b, range(-args.max_offset, args.max_offset + 1), args.far)
        if not r:
            print(f"\n── {path}\n   VERDICT  NO OVERLAP — no offset puts these runs on top of each other.")
            ok = False
            continue
        d = r["offset"]
        _, overlap = score(a, b, d)

        print()
        print(f"── {path}")
        print(f"   offset            {d:+d} frames   "
              f"(reference frame {max(0, d)} == this run's frame {max(0, -d)})")
        print(f"   overlap           {overlap} frames")
        print(f"   score at offset   {r['best']:.4f}   "
              f"(0 = identical, ~2 = unrelated; two native renders of one scene "
              f"at different resolutions sit near 0.2)")
        print(f"   background        {r['background']:.4f}   "
              f"(median over offsets >= {args.far} frames away)")
        print(f"   depth             {r['depth'] * 100:.1f}% of the background, "
              f"{r['sigmas']:.0f} sigma below it")
        print(f"   best far rival    {r['rival']:.4f}")
        print(f"   curve             {profile(r['scores'], d)}")

        # The acceptance test that actually carries the weight. Re-derive the
        # offset independently inside each chunk of the overlap: ten chunks
        # landing on the same answer is far stronger evidence than the shape of
        # the global minimum, and a run that drifted cannot fake it.
        lo, hi = max(0, d), min(len(a), len(b) + d)
        step = max(16, (hi - lo) // args.chunks)
        walk = []
        for s0 in range(lo, hi - step + 1, step):
            sub_a = a[s0 : s0 + step]
            sub_b = b[s0 - d - 8 : s0 + step - d + 8]
            if len(sub_b) < step + 16:
                continue
            sub = basin(sub_a, sub_b, range(-8, 9), 4)
            if sub:
                walk.append(sub["offset"] + 8)
        spread = (max(walk) - min(walk)) if walk else 0

        print(f"   per-chunk drift   {walk}  (all equal = frame-locked)")
        print()

        if r["depth"] < 0.5:
            print("   VERDICT  NO MATCH — aligning barely improves on offsets that are")
            print("            plainly wrong, so there is nothing here to align. Different")
            print("            scenes, or one recording is not what it is named.")
            ok = False
        elif r["rival"] < r["best"] * 1.25:
            print("   VERDICT  AMBIGUOUS — an offset far from this one scores nearly as")
            print("            well, so the scene repeats and this answer is a guess.")
            print("            Check it by eye before trusting it.")
            ok = False
        elif spread > 1:
            print(f"   VERDICT  DRIFT — the offset moves by {spread} frames across the run.")
            print("            No constant offset aligns these. They were not recorded on a")
            print("            common time grid: a fixed-duration benchmark with no frame cap,")
            print("            dropped capture frames, or a scene that is not deterministic.")
            print("            Re-record. Trimming will NOT fix this.")
            ok = False
        else:
            print("   VERDICT  ALIGNED — drop the leading frames and keep the common length:")
            print(f"            reference: skip {max(0, d)}, keep {overlap}")
            print(f"            this run : skip {max(0, -d)}, keep {overlap}")

    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
