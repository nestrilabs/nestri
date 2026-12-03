# v4 Plan 2B1 acceptance — two windows, one subscription

This is the operational runbook and the recorded run for Plan 2B1: nescope
publishes a real window catalog, neshub mirrors it and imports each subscribed
window's committed DMA-BUF, and one `nesvideo` connection presents one chosen
window from the catalog.

The repeatable test is `cargo test -p neshub v4::two_window_tests`. The run
below was made on this host on 2026-12-03 (AMD Radeon RX 9060 XT, RADV, H.264
Vulkan Video, live Wayland session).

## Prerequisites

- `nescope`, `neshub` and `nesvideo` built:
  `cargo build -p nescope -p neshub -p nesvideo`
- A render node, `/dev/dri/renderD128` on this host.
- Two Wayland clients that present DMA-BUFs for the streaming proof:
  `vkcube` (vulkan-tools) and, for a terminal, `alacritty`.
- `foot` for the catalog-only half of the plan's recipe. **foot presents
  through `wl_shm`, not DMA-BUF**, so its window is catalogued and refused —
  see "foot is catalogued but not a 2B1 source" below.

## Runbook

Use a private `XDG_RUNTIME_DIR` so nescope's Wayland socket cannot collide with
the desktop session's.

```sh
BASE=/tmp/task10
mkdir -p "$BASE/run" && chmod 700 "$BASE/run"
XDG_RUNTIME_DIR="$BASE/run" \
  ./target/debug/neshub --v4 --relay none --window-ipc "$BASE/window.sock" \
  >"$BASE/neshub.log" 2>&1 &
# The hub prints "v4 ticket: nestri:..." once the endpoint is online.
TICKET=$(grep -o 'nestri:[^ ]*' "$BASE/neshub.log" | head -1)

XDG_RUNTIME_DIR="$BASE/run" \
  ./target/debug/nescope --socket task10-wayland \
    --width 1920 --height 1080 \
    --window-ipc "$BASE/window.sock" --render-device /dev/dri/renderD128 \
  >"$BASE/nescope.log" 2>&1 &

# Wait for "$BASE/run/task10-wayland" to appear, then the clients.
XDG_RUNTIME_DIR="$BASE/run" WAYLAND_DISPLAY=task10-wayland \
  foot -a task10-foot -e sh -c 'while :; do date +%s.%N; sleep 0.05; done' \
  >"$BASE/foot.log" 2>&1 &
XDG_RUNTIME_DIR="$BASE/run" WAYLAND_DISPLAY=task10-wayland \
  vkcube --wsi wayland --width 800 --height 600 >"$BASE/vkcube.log" 2>&1 &
```

`foot` is kept redrawing so its commits keep arriving; `vkcube` renders
continuously.

Catalog and one-window streaming:

```sh
./target/debug/nesvideo --v4 --ticket "$TICKET" --list-windows
./target/debug/nesvideo --v4 --ticket "$TICKET" --window <id> \
  --codec h264 --bitrate-kbps 4000
```

`--list-windows` prints one line per entry and exits without subscribing:

```
id=<id> title="<title>" app=<app-id> role=Regular size=<w>x<h> primary=<bool> \
  focused=<bool> fullscreen=<bool> sources=0x<flags> overlays=<bool>
```

`sources=0x01` is `COMPOSITOR` (a committed, fenced DMA-BUF); `0x00` means the
window is catalogued but cannot be a 2B1 source.

The host serves **one client at a time**. A killed `nesvideo` leaves its QUIC
connection until the host notices, so after stopping one run wait for
`v4 client gone` in `$BASE/neshub.log` (or about 35 seconds) before starting
the next. A second dial during that window is refused and `nesvideo` retries
for a few seconds.

## Recorded run A — the plan's foot + vkcube recipe

Command shape: nescope 1920x1080, `foot` (as above) and `vkcube` 800x600.

`--list-windows`:

```
id=1 title="foot" app=task10-foot role=Regular size=1920x1066 primary=false focused=false fullscreen=false sources=0x00 overlays=false
id=2 title="vkcube" app=- role=Regular size=1920x1080 primary=true focused=true fullscreen=false sources=0x01 overlays=false
```

`--window 1` (foot):

```
INFO nesvideo: v4 window selected from the host catalog window=1 width=1920 height=1066 title=foot
WARN nesvideo::v4: the host has no source for the selected window; subscription dropped until the next catalog change
     window=1 the window has no capture source available
INFO nesvideo::v4: v4 counters received_fps=0 ... frames_total=0 bytes_total=0 decoded_total=0
```

The refusal is the typed `CAPTURE_UNAVAILABLE` (`0x030B`) the plan requires
before any session exists. No session, no encoder, no frames.

`--window 2` (vkcube): stream assigned at 1920x1080, H.264, 4 Mbps:

```
INFO nesvideo::v4: v4 stream assigned stream=1 codec="h264"
INFO nesvideo::v4: v4 counters received_fps=299 datagrams_per_s=2369 bytes_per_s=2503240 decoded_fps=298 ... decoder_overwritten=0 decoder_discarded=0 ignored_datagrams=0
INFO nesvideo::v4: v4 counters received_fps=306 datagrams_per_s=2417 bytes_per_s=2552101 decoded_fps=306 ... decoder_overwritten=0 decoder_discarded=0 ignored_datagrams=0
```

Steady state: **299–306 received fps, 298–306 decoded fps, 2.50–2.55 MB/s**,
zero decoder overwrites, discards and ignored datagrams, 2129 frames decoded in
the 7-second sample.

Host: `created one pixelforge encoder ... window=2 width=1920 height=1080
peak_kbps=4000 active=1 limit=8`, and the imported picture is
`B8G8R8A8_UNORM` with `conversion=Shader`.

### foot is catalogued but not a 2B1 source

Two independent observations:

1. `foot`'s window is live and focused, yet the catalog says `sources=0x00`
   while `vkcube`'s says `0x01`. nescope's `sources_for` returns
   `SourceRefusal::NotDmabuf` when its committed buffer is not a DMA-BUF, and
   keeps the catalog entry with `CaptureSources::NONE`.
2. `foot`'s own Wayland traffic (`WAYLAND_DEBUG=1`) shows `wl_shm_pool.create_pool`
   and `wl_shm_pool.create_buffer` for its pixels; the only
   `zwp_linux_dmabuf_v1` line is the registry announcement, with no buffer
   creation.

This is the plan's premise colliding with 2B1's constraint: "one source in 2B1:
the compositor's committed buffer. No renderer, no composition, no CPU copy."
A `wl_shm` buffer has no DMA-BUF to import, and converting it would be the copy
2B1 forbids. foot is therefore catalogued, selectable, and refused with
`CAPTURE_UNAVAILABLE` — the shape the plan specifies for a window with no
complete compositor buffer. `--window <foot-id>` cannot receive the foot
buffer without adding a shm→DMA-BUF path, which is outside this plan.

## Recorded run B — two DMA-BUF windows

Command shape: nescope 1920x1080, `alacritty` (GL/EGL) and `vkcube` 800x600.

```
id=1 title="Alacritty" app=Alacritty role=Regular size=1920x1080 primary=false focused=false fullscreen=false sources=0x01 overlays=false
id=2 title="vkcube" app=- role=Regular size=1920x1080 primary=true focused=true fullscreen=false sources=0x01 overlays=false
```

`--window 1` (Alacritty): the first buffer was 1920x1045, not the catalog's
1920x1080, and the client did what 2B1 specifies — it re-subscribed at the
buffer size:

```
INFO nesvideo::v4: the selected window resized; re-subscribed at the new buffer size window=1 width=1920 height=1045
INFO nesvideo::v4: v4 stream assigned stream=2 codec="h264"
INFO nesvideo::v4: v4 counters received_fps=18 ... bytes_per_s=150029 decoded_fps=18 ... decoder_overwritten=0 decoder_discarded=0
INFO nesvideo::v4: v4 counters received_fps=20 ... bytes_per_s=211306 decoded_fps=20 ... decoder_overwritten=0 decoder_discarded=0
```

Steady state: **18–20 received/decoded fps, 0.11–0.21 MB/s** (a terminal with a
clock updating 20 times a second; the rate is the source's, not a cap),
135 frames decoded in the sample, no losses.

`--window 2` (vkcube): **302–307 received fps, 301–307 decoded fps, 2.53–2.55
MB/s**, zero overwritten/discarded/ignored, 2131 frames decoded.

Host: one pixelforge encoder per session — `window=1` at `1920x1045` and
`window=2` at `1920x1080`, each `format=B8G8R8A8_UNORM conversion=Shader
peak_kbps=4000`.

## Zero-copy

The path is zero-copy in the sense 2B1 claims: the compositor exports a
DMA-BUF, neshub imports it as a `VkImage` on the process's one `VideoContext`,
and the pixelforge encoder reads that image. There is no host-memory readback,
no CPU copy and no composition step. The evidence in the recorded run is the
encoder handoff (`format=B8G8R8A8_UNORM conversion=Shader` on the same
context) and the frame rate: ~300 fps of 1080p import + H.264 encode at 4 Mbps
with zero dropped/overwritten frames. What is *not* zero-copy is the encoder's
own colour conversion (`conversion=Shader`), which is a GPU shader pass inside
pixelforge, not a host copy.

## Unsignalled-fence proof

`cargo test -p neshub v4::two_window_tests::an_unsignalled_fence_delays_the_frame_until_it_signals`

The test:

1. binds the production `WindowIpcServer`, dials it with a real
   `SOCK_SEQPACKET` socket the way nescope does, and serves the production
   `V4Server` on a real iroh endpoint;
2. sends `WindowOpened` over that socket, subscribes a real `V4Client`, and
   reads the host's `BufferRequest` back;
3. sends one `BufferFrame` whose plane descriptor is `/dev/null` and whose last
   descriptor is the read end of a real `pipe(2)`, deliberately unsignalled;
4. waits until the importer is inside the production `wait_for_fence`, then
   asserts that no frame was imported and that `V4Client::next` delivers no
   media for 300 ms;
5. writes one byte to the pipe and asserts that the same frame
   (`window=7 seq=1`) is imported once, encoded and delivered, followed by
   `BufferAck { window: 7, seq: 1 }` on the compositor socket.

Result on this host:

```
running 1 test
test v4::two_window_tests::an_unsignalled_fence_delays_the_frame_until_it_signals ... ok
test result: ok. 1 passed; 0 failed
```

The production importer uses the same function with a 100 ms bound and returns
`ImportError::FenceTimeout`; the test uses a longer bound only so it can hold
the pipe open long enough to observe the wait. A fence that never signals is a
typed import failure, the frame is dropped, and its buffer is still acked — the
compositor is never stalled.

## Automated two-window test

`cargo test -p neshub v4::two_window_tests -- --nocapture --test-threads=1`:

```
two-window acceptance: ids 1 (1280x720), 2 (1280x720); frames [1, 2, 3, 4, 5, 6] / [1, 2, 3, 4, 5, 6]; imported 13
test v4::two_window_tests::two_windows_are_catalogued_and_one_is_subscribed ... ok
test v4::two_window_tests::an_unsignalled_fence_delays_the_frame_until_it_signals ... ok
test result: ok. 2 passed; 0 failed
```

The live test spawns the real `nescope` binary with a private
`XDG_RUNTIME_DIR`, lets it launch two real `vkcube` clients, and reads the
catalog over the production window socket. It then:

- asserts two distinct nonzero ids and `COMPOSITOR` sources;
- subscribes to each in turn with the real `V4Client` and asserts that every
  delivered payload names the subscribed window and an increasing sequence;
- asserts that the compositor exported **no** buffer for the second window
  before it was subscribed, and none for the first after its subscription
  ended (the request set follows subscriptions, not the catalog);
- asserts that each window's sequence advanced past its first frame, which is
  only possible if every `BufferAck` released nescope's held `wl_buffer`.

When the host has no `nescope` binary, `vkcube` or `/dev/dri/renderD128`, the
live test prints `SKIP ...` with the reason instead of failing. Set
`NESFLOW_REQUIRE_LIVE_COMPOSITOR=1` to make a missing prerequisite a failure —
the acceptance run above uses that.

## What is not covered

- A second client while one is connected: the host serves one at a time (Plan
  2A behaviour, unchanged).
- Multi-window presentation: one client shows one window.
- `wl_shm` windows (foot): catalogued, refused, no conversion path.
- Audio, input, FEC, overlay and layer surfaces: later plans.
