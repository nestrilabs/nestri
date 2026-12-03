# v4 Plan 2B2 — the layer fallback and the source switch

This is the third executable slice of Nestri v4. nescope already catalogues a
window's committed compositor buffer. 2B2 adds the other producer: the
`nescapture` implicit layer names the Vulkan surface the client presents to, so
nescope can advertise `LAYER` for a window whose compositor buffer is missing
or unusable, and neshub can carry that window's already-encoded frames. A change
of producer under a live session is a catalog change, a client re-subscribe and
a keyframe — never a delta against a picture from the other source.

The acceptance run and its exact numbers are in
[`v4-plan2b2-acceptance.md`](v4-plan2b2-acceptance.md).

## What the slice does

- **nescapture** names every native surface it creates (Wayland, XCB, Xlib) and
  announces it to nescope over a same-uid `SOCK_SEQPACKET` registry. When the
  encoder that produces the captured frames starts, it announces the picture
  that encoder really produces: codec id, width, height, fps, bit depth and
  chroma. A surface that has been named but has not announced a picture is a
  candidate, not a source. The layer never reads a pid from the payload: the
  registry and the frame socket both take the sender from the kernel's
  `SCM_CREDENTIALS`.
- **nescope** maps `(pid, surface key)` onto the catalogued `WindowId` — by
  `(pid, protocol id)` for Wayland and by X11 window id for X11 — and composes
  each window's `sources` with one rule: the compositor's answer plus `LAYER`
  when a layer names the window and the window has no overlays. An X11 surface
  carries no pid, so an X11 window is matched by its XID alone; that is
  same-uid trust in the registry socket, not proof that the announcing process
  is the window's client, and it must not be read as cross-pid attribution. It
  publishes a `LayerStream` pid binding when the layer bit turns on and
  re-sends it on a hub re-subscribe, so a lost binding datagram self-heals —
  including for an unmapped window, where the catalog identity is the only one
  left. An unmapped X11
  window keeps its catalog entry and its id, loses `COMPOSITOR`, and keeps
  `LAYER` while its swapchain exists.
- **neshub** reads the layer's already-encoded datagrams from its video socket,
  attributing each to its sender pid and then to the window the compositor
  bound to that pid. `SourceMap` selects exactly one producer per window:
  `COMPOSITOR` whenever it is complete, `LAYER` only when it is the sole source
  and the window has no overlays. A layer frame is published into that window's
  encoded slot and handed to the sessions whose map selects `LAYER`; a
  compositor frame for the same window is dropped (and still acked, because
  nescope is holding the buffer).
- **nesvideo** follows the catalog: a `WindowChanged` for the selected window
  re-subscribes at the advertised picture. The new session waits for a
  keyframe, so a delta from the new source is never decoded against a reference
  from the old one.

## The selection and switch rules

| Rule | Where it is proved |
| --- | --- |
| the compositor is preferred while its bit is set | `v4::host` switch tests, `v4::hybrid_factory` |
| `LAYER` is selected only when it is the sole source and the window has no overlays | `v4::hybrid_factory`, `v4::host` |
| a layer surface without an announced picture is not a source | `nescope::layer_map`, `nescope::state` |
| a frame from pid A is never attributed to pid B's window | `v4::capture_loop` credential tests |
| a layer codec or picture that disagrees with the catalog is dropped, not published | `v4::host::a_layer_frame_with_another_codec_is_not_published`, `..._picture...` |
| a source change retires only that window's sessions | `v4::host::a_source_change_does_not_touch_another_window` |
| the refusal precedes the `WindowChanged` that asks for a re-subscribe | `v4::host::a_switch_refusal_precedes_the_catalog_broadcast` |
| one switch event is one `WindowChanged`, one `BufferCancel`, one re-subscribe (the live X11 unmap also emits a focus `Changed`; only the source record re-subscribes) | `v4::host::a_source_switch_emits_window_changed_then_one_re_subscribe` |
| a switched session emits no delta before a keyframe | `v4::host::a_switched_session_waits_for_a_keyframe` |
| a switch to the layer advertises the layer's picture, not the retired buffer's size | `v4::host::a_switch_to_the_layer_advertises_the_layer_picture` |

The switch sequence, in wire order:

1. nescope composes a new record and sends `Changed` to the hub with the new
   `sources`.
2. neshub retires that window's sessions and writes one `CAPTURE_UNAVAILABLE`
   per watching client **before** the catalog broadcast.
3. neshub drops the asked-for window with one `BufferCancel` when the last
   session leaves, and sends one `BufferRequest` when the client re-subscribes.
   nescope only receives both; on the request it re-sends the layer pid
   binding, so a lost `LayerStream` heals on the next subscription.
4. The new session starts with `awaiting_keyframe = true`. The compositor
   branch asks its pixelforge encoder for an IDR; the layer branch forwards
   `request_keyframe` to the capture process. No delta is emitted until an
   independently decodable picture arrives.

## Sockets and trust

| path | direction | carries |
| --- | --- | --- |
| `$XDG_RUNTIME_DIR/nestri-layer.sock` (`/tmp` fallback) | nescapture → nescope | surface `Added`/`Removed` and the encoder's `Format` |
| `$XDG_RUNTIME_DIR/nestri-window.sock` (`/tmp` fallback) | nescope → neshub | catalog, `LayerStream`/`LayerGone`, buffer frames |
| `--video-ipc` (`/tmp/nestri-video.sock`) | nescapture → neshub | already-encoded layer frames |
| `--stats-ipc` / `nescapture-cmd.sock` | both ways | encoder stats and commands |

The layer registry is `0600` and reads every message with `SO_PASSCRED`; a
message without `SCM_CREDENTIALS`, or from another uid, is dropped, never
attributed. The layer's video socket is bound `0600` on the pid-attributed path and
`0666` on the synthetic 2A path, and the attributed path is read with
`SO_PASSCRED` + `recvmsg`; the pid is taken from the credential record, never
from the datagram. nescapture refuses a registry socket owned by another uid
(`SO_PEERCRED` at connect). A missing registry or video socket disables the
fallback with one warning and never the compositor.

## Running the slice

```sh
cargo build -p nescope -p neshub -p nesvideo -p nescapture

# nescope dials the hub's window IPC and binds the layer registry; the hub
# binds the catalog and the layer's video socket.
./target/debug/neshub --v4 --relay none \
  --window-ipc "$XDG_RUNTIME_DIR/nestri-window.sock" \
  --video-ipc "$XDG_RUNTIME_DIR/nestri-video.sock"
./target/debug/nescope --socket nescope-0 --width 1920 --height 1080 \
  --render-device /dev/dri/renderD128 \
  --window-ipc "$XDG_RUNTIME_DIR/nestri-window.sock"

# The layer must be in the workload's process, not nescope's.
NESCAPTURE_ENABLE=1 NESCAPTURE_IPC_PATH="$XDG_RUNTIME_DIR/nestri-video.sock" \
  WAYLAND_DISPLAY=nescope-0 ./game

./target/debug/nesvideo --v4 --ticket "$TICKET" --list-windows
./target/debug/nesvideo --v4 --ticket "$TICKET" --window <id> \
  --codec h264 --bitrate-kbps 4000
```

`--list-windows` reports `sources=0x01` for a compositor-only window, `0x02`
for a layer-only window, `0x03` when both are advertised, and `0x00` when
neither is.

The full runbook, the private runtime directory and the one-client cooldown are
in the acceptance document.

## Known boundaries

| Not in 2B2 | Follow-on |
| --- | --- |
| more than one captured surface per process | Plan 3, or a per-surface handoff |
| per-client layer encode isolation: the window's layer bytes are one shared stream | Plan 3 decides between the shared stream and a raw DMA-BUF handoff |
| overlay/popup windows on the layer path: they keep `COMPOSITOR` and never advertise `LAYER` | later completeness work |
| `wl_shm` clients: still catalogued, refused, no conversion | a shm↔DMA-BUF decision |
| more than one client at a time | Plan 3 |
| audio, input, FEC, multi-window presentation | Plan 3 and later |

## Tests

- `cargo test -p neshub v4::host` — the switch, keyframe gate, layer frame
  routing and per-window isolation tests, including
  `a_source_switch_emits_window_changed_then_one_re_subscribe`.
- `cargo test -p neshub v4::capture_loop` — sender-pid attribution and the
  same-uid drop.
- `cargo test -p nescope layer_map` / `cargo test -p nescope` — source
  composition, pending keys, format-before-window and retraction.
- `cargo test -p nescapture layer_surface` / `layer_ipc` — surface naming and
  the registry wire.
- `cargo test --workspace` / `cargo check --workspace` — the whole tree.
