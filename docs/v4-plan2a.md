# v4 Plan 2A — layer-capture slice

This is the first executable slice of Nestri v4: one Vulkan-layer-captured
1080p60 window, sent over the v4 wire and iroh 1.6, presented in a real
`nesvideo` window. It is deliberately narrower than the v4 design.

## What `--v4` does

- Runs `neshub --v4` as a one-client, one-window host.
- Reads encoded video from the existing `nescapture` Unix IPC (the Vulkan
  implicit layer), not from a new compositor capture path.
- Advertises one synthetic window, `window 1`, and assigns one stream.
- Sends video on QUIC datagrams; control, reports and keyframe requests stay on
  one reliable bidi stream.
- Runs `nesvideo --v4` as a single-window client, decoding through the existing
  `nesrecon` Vulkan path.
- Carries H.264 in the 2A host. H.265 and AV1 are registered in the v4 codec
  list, but `--v4` pins H.264 and refuses a different `NESCAPTURE_CODEC`; the
  manual baseline uses H.264. PyroWave is a registered v4 codec id (`4`) but is
  refused until its v4 framing and client decode exist.
- Uses no FEC, no audio, no input, no overlay and no multi-window logic.

The v2 path is unchanged. v2 and v4 do not interoperate: different ALPN, wire
version and mode flags.

## Running the slice

Build the three binaries and start a capture producer in `nescope`:

```sh
cargo build --release -p neshub -p nesvideo -p nescapture

NESCAPTURE_ENABLE=1 NESCAPTURE_CODEC=h264 NESCAPTURE_FPS=60 \
  nescope --width 1920 --height 1080 --fps 60 -- vkcube
```

Start the host and client. The client must not run its own capture layer, or it
will capture itself, mix its window into window 1 and steal the layer's global
command socket:

```sh
./target/release/neshub --v4 --relay none
DISABLE_NESCAPTURE=1 ./target/release/nesvideo --v4 --codec h264 --bitrate-kbps 10000
```

In 2A the captured surface is the compositor output (`nescope`'s swapchain),
not the game's own window. A game window is visible because the compositor
composed it. Per-window capture is Plan 2B.

The measured baseline and its logs are in
[`v4-plan2a-acceptance.md`](v4-plan2a-acceptance.md). The repeatable in-process
test is `cargo test -p neshub v4::e2e_tests`.

## Known boundary

| Not in 2A | Follow-on |
| --- | --- |
| window catalog and stable window IDs | Plan 2B |
| compositor-first capture / per-window surfaces | Plan 2B |
| more than one client or window | Plan 3 |
| per-client encoder and dynamic FEC | Plan 3 |
| audio, input, overlay, lobby | Plan 3 and later |
| PyroWave v4 framing and decode | later codec plan |

`neshub --v4` serves one connection and exits when that client disconnects; a
restart is expected in 2A. `nesvideo --v4` displays one window and has no
reconnect or input path.
