# v4 Plan 2B1 — compositor buffers without compositing

This is the second executable slice of Nestri v4: nescope owns window identity
and exports each window's committed compositor buffer, neshub imports that
DMA-BUF into Vulkan and encodes it with one pixelforge encoder per client
session, and the client sees a real multi-window catalog and picks one window
to present. Nothing renders the composition and nothing is copied through host
memory.

The acceptance run and the exact numbers are in
[`v4-plan2b1-acceptance.md`](v4-plan2b1-acceptance.md).

## What the slice does

- **nescope** publishes a catalog over a Unix `SOCK_SEQPACKET` socket with
  `SCM_RIGHTS`: `WindowOpened/Changed/Closed`, `PrimaryChanged`, and — only for
  a window the hub asked for — `BufferFrame` with one fd per plane plus a
  mandatory sync-file fd. It holds the renderer `Buffer` until the hub's
  `BufferAck`, so the compositor cannot reuse pixels an encoder is reading.
  `--window-ipc` defaults to `$XDG_RUNTIME_DIR/nestri-window.sock` (falling back to `/tmp/nestri-window.sock` only when `XDG_RUNTIME_DIR` is unset). A missing hub disables
  catalog publishing and leaves the compositor usable.
- **neshub** mirrors the catalog into `HostSession`, requests buffers only for
  subscribed windows, imports each frame with
  `VK_EXT_external_memory_dma_buf`/`VK_EXT_image_drm_format_modifier`, and
  creates one pixelforge encoder per `(client, window, codec, profile)`. A frame
  is acknowledged only after `HostSession::handle` has encoded every session;
  a failed import is counted, logged and still acknowledged.
- **nesvideo** returns catalog changes as events, prints them with
  `--list-windows`, and selects one window with `--window <id>` (or the primary
  hint when no id is given). It never silently substitutes the primary for an
  id that is not catalogued.

## The invariants the tests defend

| Invariant | Where it is proved |
| --- | --- |
| ids are stable and never reused within a nescope session | `apps/nescope/src/catalog.rs`, `catalog` tests |
| a frame without a fence descriptor is refused before any plane or device work | `v4::compositor_import::tests::a_frame_without_a_sync_fd_is_refused`, `an_unsignalled_fence_refuses_the_import_before_vulkan` |
| an unsignalled fence creates no image until it signals (`IMAGE_CREATIONS` unchanged, then one) | `v4::compositor_import::tests::an_unsignalled_dmabuf_fence_creates_no_image_until_it_signals` (GPU-gated) |
| an unsignalled fence produces no encoded frame, then the same frame proceeds | `v4::two_window_tests::an_unsignalled_fence_delays_the_frame_until_it_signals` |
| a `BufferAck` releases the held `wl_buffer` only after encoding | `v4::host` frame-path tests; the live test's advancing sequence |
| a stale buffer is not re-sent as new | `v4::frame_store` sequence rules |
| a profile that disagrees with the imported picture is refused before `StreamAssigned` | `v4::pixelforge_encoder`, `v4::host` |
| a second client never touches the first client's encoder | `v4::pixelforge_encoder` bitrate-isolation tests |
| only a subscribed window is requested and exported | `v4::window_ipc`, `v4::two_window_tests` (per-phase frame counts) |

## Running the slice

```sh
cargo build -p nescope -p neshub -p nesvideo
./target/debug/neshub --v4 --relay none --window-ipc "$XDG_RUNTIME_DIR/nestri-window.sock"
./target/debug/nescope --socket nescope-0 --width 1920 --height 1080 \
  --window-ipc "$XDG_RUNTIME_DIR/nestri-window.sock" --render-device /dev/dri/renderD128
# start the game/desktop clients against WAYLAND_DISPLAY=nescope-0
./target/debug/nesvideo --v4 --ticket "$TICKET" --list-windows
./target/debug/nesvideo --v4 --ticket "$TICKET" --window <id> \
  --codec h264 --bitrate-kbps 4000
```

The full runbook, the separate `XDG_RUNTIME_DIR` rule and the one-client-at-a-
time cooldown are in the acceptance document.

## Known boundary

| Not in 2B1 | Follow-on |
| --- | --- |
| `wl_shm` windows (e.g. `foot`): catalogued, refused with `CAPTURE_UNAVAILABLE` | Plan 2B2 or a later shm↔DMA-BUF decision |
| layer surfaces, popups and `(pid, object id)` mapping | Plan 2B2 |
| source completeness selection and keyframe-on-source-switch | Plan 2B2 |
| more than one client at a time | Plan 3 |
| multi-window presentation, audio, input, FEC, overlay | Plan 3 and later |
| PyroWave v4 framing and decode | later codec plan |

A window is catalogued only with a stable nonzero `WindowId`. A window without
a complete, fenced compositor DMA-BUF — no buffer yet, a non-DMA-BUF buffer, or
an unexportable fence — stays in the catalog with `sources = NONE` and a
subscription to it is refused before a session exists. That is why a terminal
like `foot` appears in `--list-windows` and cannot be streamed in this slice.

## Tests

- `cargo test -p neshub v4::two_window_tests` — the always-runnable fence
  ordering smoke test; the live two-window test is ignored here.
- `cargo test -p neshub v4::two_window_tests -- --ignored` — the live
  two-window acceptance. It requires a `nescope` binary, `vkcube` and a render
  node and fails (never skips) when one is missing; it also refuses a
  `nescope` binary older than `apps/nescope/src`.
- `cargo test -p neshub v4::compositor_import -- --ignored` — the GPU-gated
  production fence test (real DMA-BUF, `IMAGE_CREATIONS` unchanged until the
  fence signals) and the one-frame H.264 encode.
- `cargo test --workspace` / `cargo check --workspace` — the whole tree.
