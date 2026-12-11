# v4 async encode — compositor path

**Goal:** encoders run off the host loop, capture keeps the newest frame per
session, and compositor buffers are acknowledged only when no encoder still
reads them.

**Design:** `docs/superpowers/specs/2026-12-08-v4-async-encode-design.md`.
**Status:** 6/6 tasks complete; acceptance recorded in `docs/v4-async-encode-acceptance.md`.

## Task 1 — nescope four-buffer export ring

**Files:** `apps/nescope/src/window_export.rs`, `apps/nescope/src/state.rs`.

`WindowExport.held` becomes a `VecDeque<HeldFrame>` bounded at
`MAX_HELD_FRAMES = 4`. A commit exports while `held.len() < 4`; `ack(window, seq)`
removes only the matching sequence and reports whether it did. `cancel`,
`close` and `cancel_all` drop every held buffer; `hide` ends none. Keep
`held_seq`/`has_hold` semantics where used, adding `held_count` and
`held_seqs`. Update every call site that assumed one hold.

Tests: four exports accepted, fifth refused; ack out of order releases only
its seq; late ack ignored; cancel/close drop all; sequences never reused; hide
keeps every hold; no client buffer lasts after cancel.

## Task 2 — frame store by sequence

**Files:** `apps/neshub/src/v4/frame_store.rs`,
`apps/neshub/src/v4/host.rs`, tests.

Store imported frames by `(window, seq)` rather than one latest cell, with the
`Arc` held until an explicit `release(window, seq)`. `get_matching` keeps its
exact-sequence rule. Add a per-frame reader count or equivalent release token
so multiple sessions can read one image; the frame is freed when the last
reader releases it. `clear`/source switch releases every frame for that window.

Tests: two sequences coexist; exact match only; releasing one keeps the other;
multiple readers; a late release is harmless; clear drops all.

## Task 3 — per-session encode worker

**Files:** new `apps/neshub/src/v4/encode_worker.rs`, `encoded.rs` if needed,
tests.

A worker owns one `ClientSession`'s encoder and accepts:
`Encode { frame: CapturedFrame, image: Arc<F> }`; it returns
`Encoded { session, frame, outputs }` or a typed failure. It has one in-flight
job and one pending slot; a newer job replaces pending and reports the replaced
frame as `Released` so its reader count can drop. No network, control or queue
work on the worker. A bounded shutdown and a panic boundary are required.

Tests with a stub encoder: latest-wins replacement; one in-flight only;
released replaced frame; panic becomes one failed session; shutdown drains.

## Task 4 — host dispatch and ack tracking

**Files:** `apps/neshub/src/v4/host.rs`, `main.rs` wiring, tests.

On a compositor frame, determine target sessions, register the frame's reader
count, and hand each worker the frame/import `Arc`. Do not block on encode;
return no video output for that frame yet. Worker completions re-enter the host
loop, packetise/FEC on the host loop as today, and emit the existing video
outputs. Emit `BufferAck` when the target count reaches zero or immediately
when there are no targets; a replaced pending frame releases its reader.
Control, reports and catalog events stay ordered on the host loop.

Tests: two sessions complete independently; slow one does not delay the other's
output/ack; replaced frame acked immediately; no subscriber acked; one session
failure acked and retires only itself.

## Task 5 — latest-wins integration and shutdown

**Files:** `apps/neshub/src/v4/host.rs`, `main.rs`, tests.

Wire the pending slot per session: captures may arrive while a worker is busy;
the newest replaces pending and the old is released. Stop/close/cancel releases
pending and in-flight frames and joins workers with a bounded wait. A worker
that outlives shutdown is abandoned without leaking a hold. Ensure no forced
keyframe on replaced captures, while explicit client requests and encoder
replacement keep the current path.

Tests: three captures during one encode leave only newest; all replaced frames
acked; close mid-encode releases and exits; no keyframe is synthesized by a
replacement; layer path is unchanged.

## Task 6 — acceptance

**Files:** `docs/v4-async-encode-acceptance.md`, tests as needed.

Record suite totals; a live compositor run with two clients and one deliberately
slow encoder (stub or debug gate) showing the fast client keeps decoding and
capture keeps exporting; frame/ack counts proving no buffer is released before
its reader finishes; latest-wins counts; clean shutdown. If a slow encoder
cannot be injected into the real build, record that limitation and use the
deterministic host tests.

One commit per task. Reports name commits, test totals, evidence and concerns.
