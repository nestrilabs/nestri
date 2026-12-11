# v4 async encode acceptance

Date: 2026-12-11 UTC. Worktree `v4-core`, commit `680b9c6` plus this record.

## Scope accepted

The compositor path no longer encodes synchronously in the host owner loop.
Each compositor session has one encode worker with one in-flight frame and one
latest-wins pending frame. `nescope` keeps a four-buffer export ring per window;
`neshub` retains imported frames by `(window, seq)` and acknowledges a frame
only when its last reader releases it. The layer path remains encoded by
`nescapture` and stays inline; it is never worker-backed and never emits a
`BufferAck`.

## Build and suites

- `cargo test --workspace`: **1705 passed, 0 failed, 29 ignored**
  (`/tmp/async-workspace-final2.log`).
- `cargo check --workspace --all-targets`: exit 0.
- `cargo fmt` clean on the touched crates; the only workspace drift is the
  pre-existing `apps/nesinit/src/services.rs`.
- Per-task reviews: all tasks Approved after fixes.

## Deterministic evidence

- `nescope`: four holds accepted, fifth refused without consuming a sequence;
  exact-seq ack; out-of-order, duplicate and late acks release nothing else;
  cancel/close drop all; hide keeps all; export refusal keeps holds and drains
  through acks.
- Frame store: multiple `(window, seq)` entries coexist; exact lookup only;
  releasing one keeps another reader's image alive; late release harmless;
  remove/clear free all.
- Worker: one in-flight, one pending; replacement returns the old frame; bitrate
  and keyframe commands stay ordered; panic becomes one failed session; stop
  releases pending; a factory-produced `Box<dyn FrameEncoder>` actually spawns.
- Host: two sessions on one frame ack only after both release; a slow worker
  does not delay the fast client; no subscriber acks immediately; refused
  submit creates no phantom holder; resize retire drains the old release once;
  close/switch/restart/shutdown ack each frame exactly once.
- Latest wins: 2 and 3 captures during one encode leave only the newest pending
  frame; each replaced frame is acked once; no keyframe is forced.
- Shutdown: requests stop on every worker, waits one 250 ms deadline, joins the
  finished ones and detaches the rest. Frames with a known-free reader set are
  acked; a frame an abandoned worker may still read is left for the compositor’s
  `cancel_all`.
- Layer: a real hybrid host with `enable_worker_encodes` and a `LAYER`-selected
  window emits media inline and never acks.

## Live run

Host `nestripc-1`, RX 9060 XT, 1280x720 compositor at 60 fps, H.265 at
3500 kbps, two clients on the same window.

```text
neshub --v4 --relay none ...
nescope --socket async-live --width 1280 --height 720 --fps 60
nesvideo --v4 --ticket <ticket> --window 2 --bitrate-kbps 3500 --codec h265   (twice)
```

Both clients decoded concurrently:

```text
client C: received_fps=20 decoded_fps=20 frames_total=117
          datagrams_total=821 ignored_datagrams=0 fec_unrecoverable=0
client D: received_fps=20 decoded_fps=20 frames_total=58
          datagrams_total=404 ignored_datagrams=0 fec_unrecoverable=0
```

The two sessions ran on one window with independent encoders and workers; no
client stalled the other. The host connected them as clients 9 and 10.

## Known limits

- **No live slow-encoder injection**: there is no production debug gate that
  makes one encoder sleep. Latest-wins, fast-vs-slow independence and ack
  ordering are proven by the deterministic host tests, not a live stall.
- Shutdown abandons a worker after 250 ms; a frame it may still read is not
  acked. The compositor socket close is what releases those holds.
- Session close and source switch still join their worker before acking, so a
  hung GPU encode can delay a close. This is deliberate: abandoning there would
  lose that buffer’s ack.
- The export ring is a fixed four buffers; it is not configurable yet.
- The layer path has no per-client async encode; it remains the shared
  `nescapture` encoder.
