# v4 Plan 2B2 acceptance — layer fallback and source switch

This is the operational runbook and the recorded run for Plan 2B2: nescope
catalogues a window's `LAYER` producer alongside its committed compositor
buffer, neshub selects one producer per window, and a change of producer under
a live session is a `WindowChanged` → one re-subscribe → one keyframe → frames
from the new source.

- acceptance binaries: `e914b1f` — the nescope / neshub / nescapture build the
  run exercised; the only uncommitted change at run time was the Task 8 unit
  test inside `host.rs`'s `#[cfg(test)]`, which is not in those binaries
- record commit: `186928d` added this file (and that test); `f991973` corrected
  its wording. Neither commit changes the acceptance binaries.
- window id / pid / surface key: `4` / `1371489` / X11 `6291456` (`0x600000`)
- sources before / after switch: `0x03` (`COMPOSITOR|LAYER`) / `0x02` (`LAYER`);
  back to `0x03` after the window is mapped again
- compositor frames / layer frames: `15` compositor frames (stream 1) before the
  first switch, `878` layer frames on stream 2 after it; `16` compositor frames
  on stream 3 after switching back
- keyframe requested after switch: yes — `IDR requested by client` at
  `17:31:13Z` and again at `17:31:45Z`; the gate itself is proved by
  `v4::host` tests, the live run shows the request and zero decoder discards
- codec/profile: layer H.264, 8-bit 4:2:0, 1920×1080@60, CBR 10000 kbps; the
  client negotiated H.264, 8-bit 4:2:0, 1920×1080@60, initial 4000 kbps
- CPU copy: no readback; layer path is encoded by nescapture
- limitations: one layer surface per process; layer frames shared by sessions
  on that window; X11 surfaces are matched by XID alone within the same-uid
  registry trust, so the X11 match is not a cross-pid proof

## Environment

| | |
| --- | --- |
| Host | AMD Radeon RX 9060 XT (RADV GFX1200), Vulkan 1.4.368, Mesa 27.0.0-devel |
| Kernel / OS | 7.4.0-rc4-1-cachyos-rc-horse, CachyOS Linux |
| Session | live Wayland (`wayland-1`), private `XDG_RUNTIME_DIR=/tmp/task8/run` |
| Compositor | nescope 1920×1080@60, `--xwayland --x-display 7`, render node `/dev/dri/renderD128` |
| Client | `vkcube --wsi xcb --width 800 --height 600` under XWayland |
| Layer | `nescapture` implicit layer in vkcube's process, H.264 CBR 10000 kbps, `NESCAPTURE_FPS=60` |
| Stream client | `nesvideo --v4 --window 4 --codec h264 --bitrate-kbps 4000` |

The host has a user-local implicit-layer manifest pointing at a release build.
The run pinned a private `XDG_CONFIG_HOME` + `XDG_DATA_HOME` whose
`vulkan/implicit_layer.d/VK_LAYER_nescapture.json` points at
`target/debug/libnescapture_layer.so`; the process maps confirm vkcube loaded
the debug layer, not the stale release one.

## Runbook

```sh
BASE=/tmp/task8
mkdir -p "$BASE/run" "$BASE/home/.local/share" \
         "$BASE/config/vulkan/implicit_layer.d"
chmod 700 "$BASE/run"

# A private manifest pointing at the debug layer. The host also has a
# user-local manifest pointing at target/release; XDG_DATA_HOME below hides it.
sed "s#/usr/lib/libnescapture_layer.so#$PWD/target/debug/libnescapture_layer.so#" \
  apps/nescapture/manifest/VK_LAYER_nescapture.json \
  > "$BASE/config/vulkan/implicit_layer.d/VK_LAYER_nescapture.json"

# 1. The hub: catalog socket + the layer's video socket.
XDG_RUNTIME_DIR="$BASE/run" \
  ./target/debug/neshub --v4 --relay none \
    --window-ipc "$BASE/window.sock" --video-ipc "$BASE/video.sock" \
  >"$BASE/neshub.log" 2>&1 &

# 2. The compositor: it dials the hub's window IPC and binds the layer
#    registry at $XDG_RUNTIME_DIR/nestri-layer.sock.
XDG_RUNTIME_DIR="$BASE/run" RUST_LOG=nescope=debug \
  ./target/debug/nescope --socket task8-wayland --width 1920 --height 1080 \
    --render-device /dev/dri/renderD128 \
    --window-ipc "$BASE/window.sock" --xwayland --x-display 7 \
  >"$BASE/nescope.log" 2>&1 &

# 3. The workload, with the layer inside *its* process.
HOME="$BASE/home" XDG_DATA_HOME="$BASE/home/.local/share" \
  XDG_CONFIG_HOME="$BASE/config" XDG_RUNTIME_DIR="$BASE/run" DISPLAY=:7 \
  NESCAPTURE_ENABLE=1 NESCAPTURE_CODEC=h264 NESCAPTURE_FPS=60 \
  NESCAPTURE_IPC_PATH="$BASE/video.sock" \
  /usr/bin/vkcube --wsi xcb --width 800 --height 600 \
  >"$BASE/vkcube.log" 2>&1 &

# 4. The catalog, then one client.
TICKET=$(grep -o 'nestri:[^ ]*' "$BASE/neshub.log" | head -1)
DISABLE_NESCAPTURE=1 ./target/debug/nesvideo --v4 --ticket "$TICKET" --list-windows
DISABLE_NESCAPTURE=1 ./target/debug/nesvideo --v4 --ticket "$TICKET" \
  --window 4 --codec h264 --bitrate-kbps 4000 >"$BASE/client.log" 2>&1 &
```

The switch trigger is an X11 unmap of the client window — the same
`publish_window_hidden` path an X11 minimize/fullscreen transition takes, and
the only way this host can remove a mapped window's committed buffer without
closing the window:

```sh
# a scratch ctypes call; not part of the tree
DISPLAY=:7 python3 x11-window.py :7 unmap 0x600000   # compositor -> layer
DISPLAY=:7 python3 x11-window.py :7 map   0x600000   # layer -> compositor
```

`XUnmapWindow` is an `X11Surface` unmap: nescope keeps the catalog entry and the
window id, sets `sources` from `COMPOSITOR|LAYER` to `LAYER`, and emits a
`Changed`. Mapping it again re-adopts the window and the same id returns with
`sources=0x03`.

## Recorded run

### Before the switch

The catalog, four seconds after vkcube mapped (`--list-windows`):

```
id=4 title="Vkcube X11" app=- role=Regular size=1920x1080 primary=true focused=true fullscreen=false sources=0x03 overlays=false
```

The layer registered and its picture was bound before the client subscribed:

```
DEBUG nescope: layer surface announced before its window; keeping it pending pid=1371489 key=LayerSurfaceKey { kind: X11, id: 6291456 }
DEBUG nescope: a layer surface announced before its window is now attributed pid=1371489 key=LayerSurfaceKey { kind: X11, id: 6291456 }
DEBUG nescope: the layer bit is on; binding the window to the layer's process window=4 pid=1371489 sources=CaptureSources(3)
DEBUG neshub: bound the layer's picture to its window window=4 pid=1371489 codec_id=1 picture=CaptureFormat { width: 1920, height: 1080, fps: 60, bit_depth: 8, chroma: 0 } registered=true changed=false
```

The client negotiated and started on the compositor branch:

```
INFO nesvideo: v4 window selected from the host catalog window=4 width=1920 height=1080 title=Vkcube X11
INFO nesvideo::v4: v4 stream assigned stream=1 codec="h264"
INFO neshub::v4::pixelforge_encoder: made a pixelforge encoder for a compositor window codec=H264 width=1920 height=1080 format=B8G8R8A8_UNORM conversion=Shader initial_kbps=4000 peak_kbps=4000
INFO nesvideo::v4: v4 counters ... received_fps=1 ... decoded_fps=1 ... frames_total=15 ... decoded_total=15
```

**Compositor frames:** 15 frames, sequence 1..15, imported and encoded between
`17:30:58.630Z` and `17:31:12.590Z` — about 1 fps. That is the X11/XWayland
pacing under a headless nescope in this run, not a cap in the switch path; the
layer branch on the same window delivered ~58 fps. The acceptance below is the
switch and the layer frames, not the compositor cadence.

### Switch to the layer

`XUnmapWindow(0x600000)` at `17:31:13.5Z`:

```
INFO  neshub::v4::host: the window's capture source changed; its session is retired window=4 retired=1 clients=1 from="compositor" to="layer"
DEBUG nescope::window_ipc: window IPC: buffer export cancelled window=4      (17:31:13.534330)
DEBUG nescope::window_ipc: window IPC: buffer export requested window=4      (17:31:13.535693)
WARN  nesvideo::v4: the host has no source for the selected window; subscription dropped until the next catalog change window=4
INFO  nesvideo::v4: the selected window's source returned; re-subscribed at the same size window=4
INFO  nesvideo::v4: v4 stream assigned stream=2 codec="h264"                (17:31:13.556543)
INFO  nescapture_layer::encode: IDR requested by client                     (17:31:13Z)
INFO  nesvideo::v4: v4 counters received_fps=58 ... decoded_fps=58 decoder_overwritten=0 decoder_discarded=0 ... frames_total=62
```

The refusal is written before the catalog broadcast (the client drops its local
subscription, then the `WindowChanged` asks it back); the host retires exactly
one session and writes one `BufferCancel` and one `BufferRequest`. nescope
receives both — the two `window IPC:` lines above are its side of the wire — and
one `StreamAssigned` follows. There is no second `StreamAssigned`.

The catalog while the window is unmapped — read after stopping the client
(`--list-windows` cannot run while the one client is connected):

```
id=4 title="Vkcube X11" app=- role=Regular size=1920x1080 primary=false focused=false fullscreen=false sources=0x02 overlays=false
```

**Layer frames:** stream 2 delivered 878 frames between the first counter after
the switch (`17:31:13.610Z`) and the last before the switch back
(`17:31:28.610Z`) — 15.0 s, 58.5 fps average, 1 208 328 bytes/s (9.67 Mbps), no
overwritten, discarded or ignored frames. The layer's own encoder line is:

```
INFO nescapture_layer::encode: (re)init encoder: H264 1920x1080 Yuv420 Eight CBR 10000 kbps Srgb → Srgb NV12
INFO nescapture_layer::capture: capture ring 1: 4 slots of 1920x1080 fmt=44 on queue family 0, read in place by the encoder
INFO nescapture_layer::present: encoding on the game's own device
```

The client's negotiated 4000 kbps did not retune the layer: the layer encodes
its one shared stream at its own 10000 kbps setting (observed 9.67 Mbps). That
is the shared-stream limitation below, not a failed negotiation.

### Switch back to the compositor

`XMapWindow(0x600000)` at `17:31:29.4Z`:

```
INFO  neshub::v4::host: the window's capture source changed; its session is retired window=4 retired=1 clients=1 from="layer" to="compositor"
DEBUG nescope::window_ipc: window IPC: buffer export cancelled window=4      (17:31:29.394039)
DEBUG nescope::window_ipc: window IPC: buffer export requested window=4      (17:31:29.396966)
WARN  nesvideo::v4: the host has no source for the selected window; subscription dropped until the next catalog change window=4
INFO  nesvideo::v4: the selected window's source returned; re-subscribed at the same size window=4
INFO  nesvideo::v4: v4 stream assigned stream=3 codec="h264"                (17:31:29.400184)
INFO  neshub::v4::pixelforge_encoder: created one pixelforge encoder for a session window=4 codec_id=1 width=1920 height=1080 peak_kbps=4000 active=1 limit=8
INFO  nesvideo::v4: v4 counters ... received_fps=1 ... frames_total=16
```

**Compositor frames after switching back:** 16 frames on stream 3 between
`17:31:29.400Z` and `17:31:44.610Z` (about 1 fps, the same XWayland pacing).
The catalog read after the map is `sources=0x03` again, same id `4`.

Every new session is born asking its encoder for a keyframe: for the compositor
branch that is `HostSession`'s create-time `request_keyframe`, which reaches
pixelforge's `request_idr`. Unlike nescapture's command socket, that request has
no log line in this run, so the evidence for it is the new encoder plus the
first compositor frame decoding cleanly (`decoder_discarded=0`). The layer
branch's request is the logged `IDR requested by client`.

### A second cycle, for the catalog bits

A second unmap at `17:31:45.589Z` repeated the same sequence (retire → one
`BufferCancel` → one `BufferRequest` → one re-subscribe → `stream=4` → `IDR
requested by client` at `17:31:45Z`), and stream 4 delivered 875 layer frames
in 15.0 s (58.3 fps) before the client was stopped. The catalog then read
`sources=0x02`; mapping the window restored `sources=0x03` without a new window
id.

### What the switch proves, and what it does not

The live run proves the wire order and the counts: one source `WindowChanged`
carrying the new sources, one refusal, one `BufferCancel`, one re-subscribe, one
`BufferRequest`, one `StreamAssigned`, an IDR request in the capture process, and
layer frames at 58–59 fps with zero decoder discards. The client does not log a
per-frame keyframe flag, so the live run cannot point at "the first delivered
frame is a keyframe" in the log; it shows the IDR request that satisfies the
gate, and the gate itself is proved by
`v4::host::a_switched_session_waits_for_a_keyframe` and
`a_source_switch_emits_window_changed_then_one_re_subscribe`.

The unmapped window emitted two catalog records (the source change, then the
focus/metadata change), so the client saw two `WindowChanged` messages but sent
exactly one `Subscribe` — the second record's `resubscribe` was empty and is
logged as `nothing to re-subscribe`. The unit test covers the single-record case
exactly.

## Unit-level switch test

```sh
cargo test -p neshub a_source_switch_emits_window_changed_then_one_re_subscribe
```

```
running 1 test
test v4::host::tests::a_source_switch_emits_window_changed_then_one_re_subscribe ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 241 filtered out
```

The test drives the production `HybridFactory`, the real pre-encoded adapter and
a stand-in compositor backend through `V4Host::handle`: it opens a window with
`COMPOSITOR|LAYER`, subscribes it, delivers one compositor frame, then sends a
`Changed` with `LAYER` only. It asserts exactly one `WindowChanged` carrying
`LAYER`, exactly one `BufferCancel`, zero `StreamAssigned` before the
re-subscribe, exactly one `CAPTURE_UNAVAILABLE`, then exactly one
`StreamAssigned` on a *new* stream after the re-subscribe. A delta published at
the old layer sequence produces no media; the first keyframe does.

## Full suite

```sh
cargo test --workspace
cargo check --workspace
```

`cargo test --workspace`: **1264 passed, 0 failed, 29 ignored** across 43 test
targets (unit, integration and doc-test), every suite `ok`. The first run at
the acceptance commit was 1256; the eight additional tests are the whole-branch
follow-up (`a_format_only_change_refuses_then_publishes_window_changed`,
the two hidden-unmapped binding tests, the refused-subscription resume, the
pid-move retract, the compositor-session-survives move, the late-binding
geometry guard, and the synthetic-socket mode check).
`cargo check --workspace`: **PASS** (`Finished dev profile`), only pre-existing
warnings (e.g. the unused `anyhow` manifest dependency reported for
`nesdoctor`).

The 29 ignored tests are the pre-existing live/GPU/device suites, unchanged by
2B2:

- neshub (5): `v4::compositor_import::tests::an_unsignalled_dmabuf_fence_creates_no_image_until_it_signals`,
  `...::an_unsignalled_fence_refuses_the_import_before_vulkan`,
  `...::a_window_dmabuf_encodes_one_frame`,
  `v4::pixelforge_encoder::tests::a_real_pixelforge_encoder_encodes_an_imported_frame`,
  `v4::two_window_tests::two_windows_are_catalogued_and_one_is_subscribed`
- nesgamepad (9): eight `kernel_tests::*` tests (including the HID template
  test) and `udev::tests::a_broadcast_for_a_monitor` — all need real kernel
  devices
- nesrecon (1): `decode::video::decoder_vaapi::tests::av1_keeps_decoding_across_a_size_change`
- nespyro (14): the encoder/decoder quality, rate-control, reference and
  transport tests that need a Vulkan Video device

## Limitations

- **One layer surface per process.** nescapture tracks the swapchain the layer
  currently captures. A process with more than one Vulkan window keeps the
  other windows on the compositor source; the layer never guesses which
  surface a frame belongs to.
- **Layer frames are shared by the sessions on that window.** The layer path
  carries already-encoded bytes through `PreEncodedFactory`: one codec, one
  picture and one bitrate per window, not per client. The client's 4000 kbps
  profile did not change the layer's 10 Mbps encode in this run. Per-client
  layer encode isolation is not claimed in 2B2; Plan 3 decides between the
  shared stream and a raw DMA-BUF handoff.
- **Overlays suppress the layer.** A window with a mapped popup or subsurface
  keeps `COMPOSITOR` and never advertises `LAYER`; the layer's main swapchain
  cannot contain the overlay.
- **`wl_shm` windows remain unsupported.** They are catalogued with
  `sources=0x00` and refused; there is no shm→DMA-BUF conversion.
- **One client at a time.** The host refuses a second dial until the first
  connection is gone (about 35 s after a killed client), unchanged from 2B1.
- **Compositor cadence in this run was ~1 fps** for the X11/XWayland client
  while the layer branch was ~58 fps. This is a property of the X11 path under
  headless nescope on this host; it is recorded rather than claimed as an
  acceptance criterion.

## What is not covered

- Multi-window presentation, input, audio, FEC and per-client layer encode
  isolation (Plan 3).
- A Wayland exclusive-fullscreen client as the layer-only trigger: this host
  has no Wayland client that hides without closing, so the recorded switch uses
  the X11 unmap path, which is the same production `publish_window_hidden`
  source composition.
- Millisecond catalog arrival timestamps: the catalog snapshots and log lines
  above are the evidence; no sub-second arrival claims are made.
