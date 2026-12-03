# v4 Plan 2A acceptance — one window, one client, 1080p60

Recorded 2026-12-03. Host and client built from `df671e2` plus the Task 7
commit that adds this file; the only behavioural change on either binary is
`V4Client::connect_with`, which `connect` now delegates to with the same
endpoint preset. The in-process test lives in
`apps/neshub/src/v4/e2e_tests.rs`.

## 1. In-process end-to-end test (repeatable)

```sh
cargo test -p neshub v4::e2e_tests
```

`one_client_receives_one_window_over_v4_iroh` binds a real host endpoint,
serves it with the production `V4Server`, and dials it with the production
`V4Client` over `ALPN_V4`. It asserts, on the wire:

| assertion | how |
|---|---|
| the handshake is answered with one catalog entry for window 1 | `WindowOpened` decoded by the real client |
| the subscription is assigned exactly one stream | `StreamAssigned`, then `ClientSession::subscription(1).stream` |
| the client receives exactly one frame for one published keyframe | one `V4Event::Frame` over a 300 ms quiet window |
| the payload is byte-identical to the published bytes | compared against the `EncodedFrame` published into the slot |
| the header is the capture's, not the host's | `frame_seq = 0`, `packet_index = 0`, `packet_count = 1`, keyframe set, `sent_us = timestamp_ms × 1000`, empty extension area |
| the frame was routed to the assigned stream and window | `frame.window == 1`, `frame.stream == assigned`, `stream.datagrams == 1` |
| a frame for another window does not reach this client | second frame event for window 2, no second delivery |
| a bitrate request reaches only the host's command sink | `TestCaptureSink` records `Bitrate(2500)`; the negotiated profile is unchanged; no media follows |
| no control envelope carries media bytes | `no_control_envelope_carries_media_bytes` reads every control frame the host writes on a real connection and searches it for the payload |

The host replaces only the two things a test process cannot have: the
`nescapture` process (its IPC datagram is built with `encode_ipc_frame` and
parsed by the production `CaptureIngest`) and its Unix command socket
(`TestCaptureSink`). Everything in between — catalog, session, packetisation,
framing, transport — is production code.

Both negative cases were verified by mutation, not assumed: corrupting one
payload byte in `V4Host::on_frame` fails the byte-identity assertion, and
deleting the host's window check leaves the observable outcome unchanged only
because the session is keyed by `(client, window)` — the client-side assertions
(`frame.window`, `frame.stream`) are what pin the route.

Full workspace: `cargo test --workspace` — 994 passed, 0 failed.

## 2. Manual 1080p60 baseline (this machine)

### Setup

| | |
|---|---|
| Host and client | the same machine (`nestripc-1`), loopback |
| GPU | AMD Radeon RX 9060 XT (RADV GFX1200), Vulkan 1.4.368 |
| Driver | Mesa 27.0.0-devel (git-be9c2e25f1) |
| Kernel / OS | 7.4.0-rc4-1-cachyos-rc-horse, CachyOS Linux |
| Capture | `nescapture` Vulkan implicit layer, in `nescope`'s process, on the game's own device |
| Captured surface | `nescope`'s own swapchain, 1920×1080, `FIFO`, BGRA8/SRGB |
| Codec | H.264, CBR 10000 kbps, 1920×1080 |
| Capture rate | 60 fps (`NESCAPTURE_FPS=60`, `nescope --fps 60`) |
| Transport | iroh 1.6.0, `--relay none`, direct loopback |
| Client decode | Vulkan Video H.264 on the same GPU (`nesrecon`), `MAILBOX` present |
| Audio | none — Plan 2A carries no audio |
| FEC | none — Plan 2A sends no parity |

### Commands (exactly as run)

```sh
cargo build --release -p neshub -p nesvideo -p nescapture

# 1. The captured process: nescope launches vkcube; the child inherits the
#    layer's enable flag.
NESCAPTURE_ENABLE=1 NESCAPTURE_CODEC=h264 NESCAPTURE_FPS=60 \
  ./target/release/nescope --width 1920 --height 1080 --fps 60 -- vkcube

# 2. The host, one synthetic window on one ALPN.
./target/release/neshub --v4 --relay none
#    -> "v4 ticket: nestri:…" in the log; the client takes it as --ticket.

# 3. The client, with the layer explicitly disabled for its own process.
DISABLE_NESCAPTURE=1 ./target/release/nesvideo --v4 --codec h264 \
  --bitrate-kbps 10000 --ticket "$TICKET"
```

Run length 40 s. The layer's own per-second counter (`present N/s, admitted
N/s, encoded N/s, dropped D`, and its stats datagram) was captured on both
sides: the host-side counter from the captured process, the client-side counter
from the same layer inside the client process, pointed at a private IPC
directory so it could not send a frame to the hub — only its present count is
used.

### Result

Measured over the 39 one-second windows after the client's subscription was
assigned (`06:01:07`–`06:01:45`), and the 35 windows of the client-side probe.

| metric | p50 | p95 | max | min |
|---|---:|---:|---:|---:|
| encoded frames/s (host layer counter) | 60 | 60 | 61 | 60 |
| capture time (host) | 0.052 ms | 0.061 ms | 0.071 ms | — |
| encode time (host, H.264 1080p, shared GPU) | 2.87 ms | 3.04 ms | 3.22 ms | — |
| presented frames/s (client window) | 60 | 60 | 61 | 60 |

| counter, over the measured window | value |
|---|---:|
| host frames dropped | 0 |
| client presents below 60/s | 0 |
| client decode or transport errors logged | 0 |

Before the client subscribed, the layer dropped 236 frames over the four
startup seconds — it has no consumer and no encoder until a client asks. That
is the documented startup behaviour, not loss in the stream.

The client log for the run:

```
INFO nesvideo::v4: v4 stream assigned stream=1 codec="h264"
INFO nesrecon::decode: codec switching from None to H264
INFO nesrecon::vulkan: vulkan: rendering on AMD Radeon RX 9060 XT (RADV GFX1200), which decodes with Vulkan Video and VA-API
```

The host log for the run:

```
INFO neshub::v4::host: advertising the synthetic layer-capture window window=1 width=1920 height=1080 fps=60
INFO neshub: v4 host ready: one synthetic window, one client, no FEC and no audio
INFO neshub::v4::host: v4 client connected remote=93c20ccb76
```

### Reading

- Frames were produced at the target rate for every measured second (39/39 at
  60–61 fps, zero drops) and the client presented at the same rate for every
  measured second (35/35 at 60–61 presents/s). This is a run that shows frames
  reaching the client at the target rate, not merely a connection.
- Encode cost 2.87 ms p50 on the same GPU that decodes, so each frame's encode
  and decode contend for the device. Both numbers are contaminated by that
  contention, exactly as the Phase 0 baseline's were; a second machine is
  required before either is a clean stage cost.
- The presented rate equals the encoded rate, which is what MAILBOX on a
  120 Hz-class desktop is expected to give: one present per decoded frame, not
  one per refresh.

### What this run does not measure

- **End-to-end latency.** Plan 2A has no overlay and no clock probe; the v4
  client carries no timing display. Nothing here is a glass-to-glass number.
- **Delivered bitrate and received frame count.** Neither the hub nor the
  client counts datagrams or bytes for a person; `ClientSession` keeps them but
  `nesvideo --v4` never prints them. The client's present rate above is the
  measurement that stands in for "received frames per second", and it is read
  from the layer inside the client, not from the client's own counters.
- **Malformed or dropped datagrams.** Nothing counts them end to end in 2A.
  The client logged no decode or transport error, and the hub logged no
  oversized or dropped datagram, but absence of a log is not a counter.
- **Loss, queueing, relays.** Loopback with relays disabled: nothing here
  exercises FEC, the rate controller or recovery, which Plan 3 owns.

## 3. Run notes and deviations

1. **The captured surface is the compositor's, not the game's.** The implicit
   layer hooks every Vulkan device in the process tree, and `nescope` draws its
   output with Vulkan. In this configuration the layer captures `nescope`'s
   1920×1080 swapchain (which contains the cube) and reports it as synthetic
   window 1. Plan 2A has no window identity, so this is the documented 2A
   boundary rather than a surprise — but it means the run is a
   compositor-output capture, not a per-window capture.
2. **The client must not run the layer.** `NESCAPTURE_ENABLE=1` exported
   globally makes every Vulkan process a capture source, and `nesvideo` is a
   Vulkan process. The first attempt of this baseline did exactly that: the
   client opened its own window, the layer inside it connected to the hub's
   video socket, and the hub then received the client's own window mixed into
   window 1, at up to 3840×2160. The recorded run gives the client
   `DISABLE_NESCAPTURE=1`; the probe run points the client's layer at a private
   IPC directory instead. This is a real operational hazard for 2A and is
   called out in the task report.
3. **The ticket is a CLI argument, not a paste.** `neshub --v4` prints
   `v4 ticket: nestri:…` in its log; `nesvideo --v4` requires `--ticket`.
4. **The client still homes on a relay.** `V4Client::connect` binds the
   production `presets::N0` endpoint, so the client's log shows it homing on
   `euc1-1.relay.n0.iroh.link`. The host runs with `--relay none`, its ticket
   carries no relay URL, and the media path is direct loopback; the relay is
   discovery infrastructure here, not the data path.

## 4. Acceptance verdict

| Plan 2A goal | verdict |
|---|---|
| one client, one window, on the new wire | met — tested in process and run for real |
| 1080p60 | met — 1920×1080 encoded and presented at 60/s, 39/39 and 35/35 windows |
| no FEC, no audio | as designed; nothing in the run contradicts it |
| media never on the reliable stream | met — asserted on the wire by the second e2e test |
| a bitrate change touches no profile and no other stream | met — asserted in the e2e test against the host's command sink |
| measured latency split | **not met** — 2A has no clock probe or overlay; the number does not exist yet |

Plan 2B needs the client-side counters (frames, bytes, datagrams, decode
rate) and a clock probe before either stage cost or latency can be called
measured.
