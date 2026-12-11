# Task 4B report — layer sessions on async hosts, pending-release drain

Base: `f588fc1` (`feat(neshub): hold a compositor frame until its last session releases it`).

The review found two defects in the Task 4B commit. Both are fixed here, each
with a regression test that fails on the old behaviour.

## 1. Worker encodes wrapped layer sessions

`V4Host::enable_worker_encodes` installed `WorkerDispatchFactory` on the hybrid
host, and `HostSession` moved **every** session created afterwards to a worker.
`WorkerDispatch::submit` looks the frame up in the compositor store by
`(window, seq)`. A layer window's bytes arrive from the layer and are published
into its `EncodedSlot`, never into that store, so every layer frame was refused
by the dispatch: the window produced zero media.

Worker-vs-inline is now a factory/window decision:

- `nessession::EncoderFactory::wants_worker(window)` — default `false`.
  A factory opts a window in; a factory that says nothing keeps the encoder on
  the host loop, which is always safe.
- `HostSession::session_encoder` asks the session factory before it hands the
  encoder to `EncodeWorkerFactory`; `false` keeps `SessionEncoder::Direct`.
- `PixelforgeFactory` answers `true` (its encoders read the frame store).
- `HybridFactory` answers `true` only when the source map selects `COMPOSITOR`
  for the window — the same `SourceEntry::selected()` rule `create` branches
  on, so the encoder a session gets and where it runs cannot disagree. A
  layer-only, or overlay-refused, window stays inline.
- Test factories that drive the worker path (`StoreFactory`, `GateFactory`,
  `WindowFactory`, `FlakyFactory`) now opt in explicitly.

Test: `v4::host::tests::a_layer_window_on_a_worker_host_still_encodes_inline_and_is_never_acked`
builds a real hybrid host, enables `enable_worker_encodes`, binds a layer pid,
subscribes to the `LAYER`-selected window and feeds `V4Event::LayerFrame`.
It asserts one media frame, no `BufferAck`, and no frame holds. On the old code
it produces zero media. A factory-unit test
(`v4::hybrid_factory::tests::only_a_compositor_window_wants_a_worker`) pins the
selection rule for compositor, dual-source and layer-only windows.

## 2. The resize retire's pending releases were never drained

`on_compositor_frame` retires sessions negotiated for another picture with
`HostSession::retire_window_for_picture`. That call stops the retired sessions'
workers and queues each frame they still held as an `EncodeReleased` in
`HostSession::pending_releases`; it returns only a count. The frame path then
took the no-subscriber early return (the retired session was the last
subscriber), which returns without calling `HostSession::handle` — the only
other place pending releases are drained. The old frame's `BufferAck` was never
sent, and the frame stayed held until some unrelated later event.

- `HostSession::drain_pending_releases` exposes the queue for a caller whose
  next step is an early return.
- `V4Host::drain_session_releases` applies them through the existing
  `session_outputs` funnel, so the last release releases the store entry and
  builds the one ack.
- `on_compositor_frame` drains immediately after
  `retire_window_for_picture`, before the no-subscriber, mismatched-capture,
  missing-store and missing-importer returns.

Test: `v4::host::tests::a_resize_retire_drains_the_old_frames_release_exactly_once`
drives one subscriber at 1920x1080 (frame seq 7 held by its worker), then
delivers a 2560x1440 frame (seq 8). It asserts the old sequence is acknowledged
exactly once (`[(1, 7)]` filtered; `[(1, 7), (1, 8)]` overall), the session is
retired, no frame remains held, and a later `poll_encode_results` does not ack
seq 7 again. On the old code the old-sequence ack is missing entirely.

## Verification

- `cargo fmt --all` (also formats a pre-existing unformatted assert in
  `apps/nesinit/src/services.rs`; `cargo fmt --all` is workspace-wide).
- `cargo test -p nessession` — 62 unit tests + 1 loopback test pass.
- `cargo test -p neshub` — 364 passed, 5 ignored, 0 failed.
- `cargo check --workspace --all-targets` — exit 0 (remaining warnings are
  pre-existing in `nesrecon`/`nesvideo`, untouched by this change).
- Both new host tests were run against the pre-fix code and failed with the
  expected symptoms (no media for the layer window; no old-sequence ack on
  resize), then passed with the fixes restored.

## Files changed

- `crates/nessession/src/encoder.rs` — `EncoderFactory::wants_worker`.
- `crates/nessession/src/session.rs` — per-window worker choice in
  `session_encoder`; `drain_pending_releases`; doc updates.
- `apps/neshub/src/v4/hybrid_factory.rs` — `HybridFactory::wants_worker` and
  its unit test.
- `apps/neshub/src/v4/pixelforge_encoder.rs` — `PixelforgeFactory::wants_worker`.
- `apps/neshub/src/v4/host.rs` — `drain_session_releases`, the drain call in
  `on_compositor_frame`, the two host regression tests, and test-factory
  opt-ins.
- `apps/neshub/src/main.rs` — comment describing the per-window decision.
- `apps/nesinit/src/services.rs` — `cargo fmt --all` only.
