# v4 Plan 2B1 acceptance — two windows, one subscription

This is the operational runbook and the recorded run for Plan 2B1: nescope
publishes a real window catalog, neshub mirrors it and imports each subscribed
window's committed DMA-BUF, and one `nesvideo` connection presents one chosen
window from the catalog.

Both windows are DMA-BUF clients: `vkcube` and `alacritty`. `foot` is not used
because it presents through `wl_shm`, and 2B1 exports only committed DMA-BUFs;
the observation is recorded below as a Plan 2B2 item.

The repeatable test is `cargo test -p neshub v4::two_window_tests -- --ignored`.
The run below was made on this host on 2026-12-03 (AMD Radeon RX 9060 XT, RADV,
H.264 Vulkan Video, live Wayland session).

## Prerequisites

- `nescope`, `neshub` and `nesvideo` built:
  `cargo build -p nescope -p neshub -p nesvideo`
- A render node, `/dev/dri/renderD128` on this host.
- `vkcube` (vulkan-tools) and `alacritty`, both of which present DMA-BUFs.
- The automated test refuses a `nescope` binary older than `apps/nescope/src`;
  rebuild it before the run rather than testing last week's binary.

## Runbook

Use a private `XDG_RUNTIME_DIR` so nescope's Wayland socket cannot collide with
the desktop session's.

```sh
BASE=/tmp/task10
mkdir -p "$BASE/run" && chmod 700 "$BASE/run"
XDG_RUNTIME_DIR="$BASE/run" \
  ./target/debug/neshub --v4 --relay none --window-ipc "$BASE/window.sock" \
  >"$BASE/neshub.log" 2>&1 &

# The hub prints "v4 ticket: nestri:..." once the endpoint is online. Poll for
# it with a bounded wait: reading the log immediately is a race.
TICKET=
for _ in $(seq 1 100); do
  TICKET=$(grep -o 'nestri:[^ ]*' "$BASE/neshub.log" | head -1)
  [ -n "$TICKET" ] && break
  sleep 0.1
done
[ -n "$TICKET" ] || { echo "neshub never printed a v4 ticket"; exit 1; }

XDG_RUNTIME_DIR="$BASE/run" \
  ./target/debug/nescope --socket task10-wayland \
    --width 1920 --height 1080 \
    --window-ipc "$BASE/window.sock" --render-device /dev/dri/renderD128 \
  >"$BASE/nescope.log" 2>&1 &

# Wait for "$BASE/run/task10-wayland" to appear, then the clients.
XDG_RUNTIME_DIR="$BASE/run" WAYLAND_DISPLAY=task10-wayland \
  alacritty -e sh -c 'while :; do date +%s.%N; sleep 0.05; done' \
  >"$BASE/alacritty.log" 2>&1 &
XDG_RUNTIME_DIR="$BASE/run" WAYLAND_DISPLAY=task10-wayland \
  vkcube --wsi wayland --width 800 --height 600 >"$BASE/vkcube.log" 2>&1 &
```

`alacritty` is kept redrawing so its commits keep arriving; `vkcube` renders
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

## Recorded acceptance run — `vkcube` + `alacritty`

Command shape: nescope 1920x1080, `alacritty` (GL/EGL) and `vkcube` 800x600.

`--list-windows`, read four seconds after both clients started:

```
id=1 title="Alacritty" app=Alacritty role=Regular size=1920x1080 primary=false focused=false fullscreen=false sources=0x01 overlays=false
id=2 title="vkcube" app=- role=Regular size=1920x1080 primary=true focused=true fullscreen=false sources=0x01 overlays=false
```

**Catalog timings:** per-entry arrival instants were not captured — nescope and
neshub do not log catalog events at info. The recorded catalog is the snapshot
`--list-windows` read four seconds after the clients started, with the ids and
sizes above; no millisecond arrival times are claimed.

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

## The foot limitation (Plan 2B2 item)

The first version of this run used `foot` as the second window. It cannot be
streamed in 2B1, and the plan now says so (`cfdc371`): foot presents through
`wl_shm`, the compositor's only 2B1 source is a committed DMA-BUF, and a
shm→DMA-BUF conversion would be the CPU copy this slice forbids.

Recorded when foot was still in the run (nescope 1920x1080, foot + vkcube):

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

Two independent observations make the cause unambiguous:

1. `foot`'s window was live and focused, yet the catalog said `sources=0x00`
   while `vkcube`'s said `0x01`. nescope's `sources_for` returns
   `SourceRefusal::NotDmabuf` when its committed buffer is not a DMA-BUF, and
   keeps the catalog entry with `CaptureSources::NONE`.
2. `foot`'s own Wayland traffic (`WAYLAND_DEBUG=1`) showed
   `wl_shm_pool.create_pool` and `wl_shm_pool.create_buffer` for its pixels;
   the only `zwp_linux_dmabuf_v1` line was the registry announcement, with no
   buffer creation.

The same run's `vkcube` (id 2) streamed at **299–306 received fps, 298–306
decoded fps, 2.50–2.55 MB/s**, zero overwritten/discarded/ignored, 2129 frames
decoded — the same path the acceptance run exercises, with foot present as a
catalogued-but-refused entry.

## Zero-copy

The path is zero-copy in the sense 2B1 claims: the compositor exports a
DMA-BUF, neshub imports it as a `VkImage` on the process's one `VideoContext`,
and the pixelforge encoder reads that image. There is no host-memory readback,
no CPU copy and no composition step. The evidence in the recorded run is the
encoder handoff (`format=B8G8R8A8_UNORM conversion=Shader` on the same
context) and the frame rate: ~300 fps of 1080p import + H.264 encode at 4 Mbps
with zero dropped/overwritten frames. What is *not* zero-copy is the encoder's
own colour conversion (`conversion=Shader`), which is a GPU shader pass inside
pixelforge, not a host copy. The manual DMA-BUF runs are the real import/encode
evidence; the automated test's importer and encoder are test seams (below).

## Unsignalled-fence proof

The production claim is proved by a GPU-gated test that calls the real
`import_window_frame`:

```sh
cargo test -p neshub v4::compositor_import::tests::an_unsignalled_dmabuf_fence_creates_no_image_until_it_signals -- --ignored --nocapture
```

The test allocates and exports a real DMA-BUF through pixelforge (the same
exported allocation a compositor client produces), builds the wire's
`BufferFrame` from its planes, and replaces the sync fd with the read end of a
real `pipe(2)` that has not been written to. It then asserts:

- `import_window_frame` returns `ImportError::FenceTimeout { timeout_ms: 100 }`;
- `IMAGE_CREATIONS` is unchanged — no `vkCreateImage` happened before the
  fence;
- after one byte is written, the same frame imports and `IMAGE_CREATIONS`
  advances by exactly one.

Result on this host:

```
running 1 test
test v4::compositor_import::tests::an_unsignalled_dmabuf_fence_creates_no_image_until_it_signals ... ok
test result: ok. 1 passed; 0 failed
```

A regression that moved image creation before `wait_for_fence` fails this test
on the counter, which is why it — not the pipe smoke test below — is the
production evidence.

The always-runnable ordering smoke test is
`an_unsignalled_fence_delays_the_frame_until_it_signals`, in
`v4::two_window_tests`:

1. binds the production `WindowIpcServer`, dials it with a real
   `SOCK_SEQPACKET` socket the way nescope does, and serves the production
   `V4Server` on a real iroh endpoint;
2. sends `WindowOpened` over that socket, subscribes a real `V4Client`, and
   reads the host's `BufferRequest` back;
3. sends one `BufferFrame` whose plane descriptor is `/dev/null` and whose last
   descriptor is the read end of a real `pipe(2)`, deliberately unsignalled;
4. waits until the importer is inside the production `wait_for_fence`, then
   asserts that no frame passed its fence and that `V4Client::next` delivers
   no media for 300 ms;
5. writes one byte to the pipe and asserts that the same frame
   (`window=7 seq=1`) is imported, encoded and delivered, followed by
   `BufferAck { window: 7, seq: 1 }` on the compositor socket.

It proves the wire-to-encoder ordering and the ack; the GPU-gated test above
proves the production image creation order.

## Automated two-window test

```sh
cargo test -p neshub v4::two_window_tests -- --ignored --nocapture --test-threads=1
```

```
two-window acceptance: nescope binary /.../target/debug/nescope
two-window acceptance: ids 1 (1280x720), 2 (1280x720); frames [1, 2, 3, 4, 5, 6] / [1, 2, 3, 4, 5, 6]; fence_passed 13
test v4::two_window_tests::two_windows_are_catalogued_and_one_is_subscribed ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 183 filtered out; finished in 2.26s
```

`--ignored` selects the live test only; the always-runnable fence ordering
smoke test runs in the default `cargo test -p neshub` (179 passed, 5 ignored).

The live test is `#[ignore]` because it spawns a compositor and GPU clients;
once selected it does not skip — a missing `nescope`, `vkcube` or render node
fails it. It logs the exact `nescope` binary it runs and refuses one older than
`apps/nescope/src`.

The two `vkcube` clients are launched by the test itself, after nescope's
Wayland socket exists, each in its own process group. They are not nescope's
`-- command`: nescope places that command in a separate group of its own
(`game_pgid`), where a signal aimed at nescope's group cannot reach it. On
shutdown the test SIGTERMs, then SIGKILLs, each client group and nescope's,
reaps every child, and asserts no process group survives.

### Test seams

The automated test is end-to-end for the catalog, the request set, the frame
path and the acknowledgements, but two substitutions are deliberate:

- `FencedImporter` replaces `CompositorImporter`. It waits the frame's real
  sync fd with the production `wait_for_fence`, then records the frame instead
  of creating a `VkImage`. The `fence_passed` counter therefore means "frames
  whose fence signalled and which reached the store", **not** "VkImage
  imports"; the real import is proved by the GPU-gated production test above
  and the manual runs.
- `TestFactory` replaces `PixelforgeFactory`. Its payload is ASCII
  `window=<id> seq=<n>`, not H.264; that is what lets the client assert which
  window's buffer reached it. The real encode is proved by the manual runs.

Everything else is production code: the `nescope` process and its Wayland
socket, the `SOCK_SEQPACKET` window IPC, the catalog mirror, `V4Server`, the
iroh endpoint, the `V4Client` transport and the media datagrams.

It:

- asserts two distinct nonzero ids and `COMPOSITOR` sources;
- waits for the observable `BufferCancel(first)` after the first subscription
  ends (the outgoing tap), instead of sleeping for a fixed time;
- subscribes to each in turn with the real `V4Client` and asserts that every
  delivered payload names the subscribed window and an increasing sequence;
- asserts that the compositor exported **no** buffer for the second window
  before it was subscribed, and none for the first after that cancel;
- asserts that each window's sequence advanced past its first frame, which is
  only possible if every `BufferAck` released nescope's held `wl_buffer`;
- asserts that no nescope or `vkcube` process group survives the test's
  shutdown.

## What is not covered

- A second client while one is connected: the host serves one at a time (Plan
  2A behaviour, unchanged).
- Multi-window presentation: one client shows one window.
- `wl_shm` windows (foot): catalogued, refused, no conversion path (2B2).
- Per-entry catalog arrival timestamps: not captured; see the note above.
- Audio, input, FEC, overlay and layer surfaces: later plans.
