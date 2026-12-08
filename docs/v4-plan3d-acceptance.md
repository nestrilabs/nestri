# v4 Plan 3D acceptance — Reed-Solomon video FEC

Date: 2026-12-08 UTC. Worktree `v4-core`, commit `4d558fc` plus this record.

## Scope accepted

Video FEC is per client, per frame, and split into independent groups when a
frame exceeds 224 data packets. Repair count comes from consecutive receiver
report deltas and the reported burst; zero loss means `R = 0`. The client
buffers groups, recovers missing shards, and never decodes partial data. There
is no retransmission and no timer-driven FEC adaptation.

## Build and suites

- `cargo test --workspace`: **1636 passed, 0 failed, 29 ignored**
  (`/tmp/task3d-workspace-final.log`).
- `cargo check --workspace --all-targets`: exit 0.
- `cargo fmt` clean on the touched crates; the only workspace drift is the
  pre-existing `apps/nesinit/src/services.rs`.
- Final whole-branch review: **Ready** at `4d558fc`.

## Deterministic evidence

- Report fields: additive round-trip and old-report defaults; received/lost
  are data-packet counts, repair traffic excluded.
- Policy: zero loss/burst => 0; loss and burst raise R; 25%/32-packet caps;
  first-report baseline, per-report deltas, counter-regression rebaseline, and
  a clean later report returning to 0.
- Host: a clean client's packets are byte-identical to Plan 2A; two clients on
  one window can get different R; per-group K/R (224/23 then 1/1) is accepted.
- Client: one-group recovery, split-group ordered assembly, duplicate/reorder,
  absent group => unrecoverable and never delivered, frame-sequence gap =>
  unrecoverable, whole-group loss raises host R through
  `unrecoverable_frames`, and a clean interval returns to zero.
- No retransmit path exists; no partial frame reaches the decoder.

## Live run

Host `nestripc-1`, RX 9060 XT, 1280x720 compositor, H.265 at 3500 kbps.

```text
neshub --v4 --relay none ...
nescope --socket task3d2-wayland --width 1280 --height 720 --fps 60
nesvideo --v4 --ticket <ticket> --window 1 --bitrate-kbps 3500 --codec h265
```

Observed:

```text
v4 counters received_fps=1 ... frames_total=1 datagrams_total=7
  decoded_total=1 fec_unrecoverable=0 fec_malformed=0 ignored_datagrams=0
```

The window decoded and no FEC-shaped packet was rejected. Zero loss correctly
produced no repair traffic; the live path does not, by itself, prove recovery.

## Known limits

- **Live loss injection is BLOCKED**: the host has no `CAP_NET_ADMIN` and
  `tc netem` on loopback needs root. Recovery is proven deterministically with
  exact group shapes, not on a real lossy path.
- The client frame deadline is 25 ms of quiet time; a frame with a hole waits
  at most that long. A completed frame behind a hole waits for the hole's
  expiry.
- A never-arriving FEC group contributes a one-packet lost floor, not its
  unknown K; the host raises repair from the `unrecoverable_frames` delta.
- Intra-refresh encode mode is deferred until pixelforge supports it. The
  eventual join rule is one keyframe at session start, with a replacement
  keyframe until the client can decode if that keyframe is lost and
  unrecoverable.
- Repair is capped at 25% of video payload and 32 packets per group; a very
  large keyframe can still be unrecoverable under extreme burst loss.
