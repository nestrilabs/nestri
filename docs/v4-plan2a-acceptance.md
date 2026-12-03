# v4 Plan 2A acceptance — one window, one client, 1080p60

Recorded 2026-12-03. Host and client built from `91619df` plus the Task 7 fix
commit (the commit that contains this file). The in-process test lives in
`apps/neshub/src/v4/e2e_tests.rs`.

**Capture here is compositor-output capture**: the implicit layer in `nescope`'s
process captures `nescope`'s own 1920×1080 output swapchain. Plan 2A has no
window identity and no per-window capture, so this is **not** a vkcube-window
capture; the cube is in the picture because the compositor composed it.

## 1. In-process end-to-end test (repeatable)

```sh
cargo test -p neshub v4::e2e_tests
```

`one_client_receives_one_window_over_v4_iroh` binds a real host endpoint,
serves it with the production `V4Server`, and dials it with the production
`V4Client` over `ALPN_V4`. It asserts, on the wire:

| assertion | how |
|---|---|
| the handshake is answered with exactly one catalog entry | `WindowOpened` for window 1, then `catalog().len() == 1` |
| the subscription is assigned exactly one stream | `StreamAssigned`, then `ClientSession::subscription(1).stream` |
| the client receives exactly one frame for one published keyframe | one `V4Event::Frame` over a 300 ms quiet window |
| the payload is byte-identical to what the host published | compared against the `EncodedFrame` the test sent; the test does **not** publish the slot, so a host that stops publishing fails the test |
| the header is the session's, and the capture's where it should be | `frame_seq = 0` — the session's per-stream counter, not the capture sequence — plus `packet_index = 0`, `packet_count = 1`, keyframe flag, `sent_us = timestamp_ms × 1000`, empty extension area, assigned stream |
| one datagram carried the frame | `stream.datagrams == 1`, `stream.bytes == payload.len()`, `stream.frames == 1` |
| a datagram for an unassigned stream is ignored | injected into the client core as the transport would; no output, `ignored_media_datagrams()` increments, no frame appears |
| a bitrate request reaches only the host's command sink | `TestCaptureSink` records `Keyframe` then `Bitrate(2500)` and nothing else; the negotiated profile is unchanged; no media follows |
| no control envelope carries media bytes | `no_control_envelope_carries_media_bytes` reads every control frame the host writes and searches it for the payload |
| a media datagram is not a control frame | the raw datagram fails `decode_control_frame` and `decode_envelope`; the scan reads the control stream for a full second after the frame |

`connect_with_uses_the_callers_endpoint` is the direct test of
`V4Client::connect_with`: a minimal, relay-disabled endpoint with a
caller-chosen idle timeout reaches the host, completes the handshake, receives
the catalog, and closes cleanly.

**Limitation — routing.** One window cannot observe wrong-window routing: a
frame for another window has no session to be packetised for, and the session
is keyed by `(client, window)`, so a misroute cannot be shown at the client in
this slice. The test therefore asserts what one window can prove (one catalog
entry, one assigned stream, one datagram, unknown streams ignored) and does not
claim `frame.window` as routing evidence. The host's own gate is unit-tested in
`host.rs` (`a_frame_for_an_unadvertised_window_produces_no_output`); a real
routing test arrives with multi-window capture.

The host replaces only the two things a test process cannot have: the
`nescapture` process (its IPC datagram is built with `encode_ipc_frame` and
parsed by the production `CaptureIngest`) and its Unix command socket
(`TestCaptureSink`). Everything in between — catalog, session, packetisation,
framing, transport — is production code.

Both guarantees were verified by mutation: removing the host's slot publish
makes the frame never arrive (the test times out with 0 frames), and changing
the injected datagram's stream to the assigned one fails the ignore assertion.

## 2. Manual 1080p60 baseline — one run, both counters

Every number below comes from a single run. The run directory was emptied
first, the session started, and both counters were read from that session's
own logs.

### Setup

| | |
|---|---|
| Host and client | the same machine (`nestripc-1`), loopback |
| GPU | AMD Radeon RX 9060 XT (RADV GFX1200), Vulkan 1.4.368 |
| Driver | Mesa 27.0.0-devel (git-be9c2e25f1) |
| Kernel / OS | 7.4.0-rc4-1-cachyos-rc-horse, CachyOS Linux |
| Capture | `nescapture` Vulkan implicit layer **in `nescope`'s process**, on the game's own device |
| Captured surface | `nescope`'s output swapchain, 1920×1080, `FIFO`, BGRA8/SRGB — compositor output, not vkcube's surface |
| Codec | H.264, CBR 10000 kbps, 1920×1080 |
| Capture rate | 60 fps (`NESCAPTURE_FPS=60`, `nescope --fps 60`) |
| Transport | iroh 1.6.0, `--relay none`, direct loopback |
| Client decode | H.264 on the same GPU (`nesrecon`; Vulkan Video and VA-API both present, decoder logs the shared device), `MAILBOX` present |
| Audio | none — Plan 2A carries no audio |
| FEC | none — Plan 2A sends no parity |

### Commands (exactly as run, one session)

```sh
cargo build --release -p neshub -p nesvideo -p nescapture

export NO_COLOR=1                       # coloured field names are not greppable
export NESCAPTURE_CODEC=h264 NESCAPTURE_FPS=60
export NESCAPTURE_IPC_PATH=/tmp/nestri-video.sock

# 1. The captured process. The layer is enabled for nescope and its child only.
NESCAPTURE_ENABLE=1 ./target/release/nescope --width 1920 --height 1080 \
  --fps 60 -- vkcube

# 2. The host: one synthetic window, one ALPN, relays off.
./target/release/neshub --v4 --relay none          # logs "v4 ticket: nestri:…"

# 3. The client, with the layer genuinely disabled for its own process.
env -u NESCAPTURE_ENABLE DISABLE_NESCAPTURE=1 \
  ./target/release/nesvideo --v4 --codec h264 --bitrate-kbps 10000 \
  --ticket "$TICKET"
```

Raw logs (`/tmp/baseline-2a/r2/`, not committed): `nescope.log`, `hub.log`,
`client.log`, `stats-host.jsonl`.

Proof the client ran no layer of its own: `grep -c nescapture client.log` is
`0` — no swapchain, no encoder, no `nescapture` line of any kind. Proof the
host's commands reached the real encoder: `nescope.log` carries `cmd listener
on /tmp/nescapture-cmd.sock` and `IDR requested by client` at the moment the
client subscribed. No bitrate change is issued in a 2A run — the client has no
rate controller — so the keyframe request is the only command the layer
receives; the bitrate path is asserted in the e2e test against the command sink.

### Result

Host side: the layer's per-second counter (`present/admitted/encoded/dropped`),
46 one-second samples from the second the client's subscription was assigned
(`04:12:00`–`04:12:45` UTC).

| metric | p50 | p95 | max | min |
|---|---:|---:|---:|---:|
| encoded frames/s | 60 | 60 | 61 | 60 |
| capture time | 0.06 ms | 0.07 ms | 0.08 ms | 0.05 ms |
| encode time (H.264 1080p, shared GPU) | 2.83 ms | 3.14 ms | 3.25 ms | 1.64 ms |

Client side: `nesvideo`'s v4 counters, 44 one-second samples in the same
session. `received_fps` is the core's count of distinct `frame_seq` values on
the assigned stream; `decoded_fps` is frames the decoder published, from the
decoder's own counter (`nesrecon::FrameCounts`).

| metric | p50 | p95 | max | min |
|---|---:|---:|---:|---:|
| received frames/s | 60 | 61 | 61 | 59 |
| decoded frames/s | 60 | 60 | 60 | 59 |
| decode submissions/s | 60 | 61 | 61 | 59 |
| datagrams/s | 1140 | 1159 | 1159 | 1121 |
| payload bytes/s | 1 249 995 (10.000 Mbps) | 1 270 859 (10.167) | 1 270 859 | 1 229 162 (9.833) |

Every measured second was at rate: 46/46 host windows at 60–61 frames encoded,
44/44 client windows at 59–61 frames received and 59–60 decoded. The delivered
payload rate was 10.000 Mbps p50 against a 10 000 kbps target, with a ±1.7 %
spread between one-second samples.

| counter, same run | value |
|---|---:|
| host frames dropped (layer counter) | 0 |
| client datagrams ignored (malformed or unassigned) | 0 |
| client frames overwritten before presentation | 0 |
| client frames discarded by the decoder | 0 |
| client frames lost to a full decoder channel | 0 |
| client frames dropped as FEC-shaped | 0 |
| client decode or transport errors logged | 0 |
| totals over 44 s | 2 639 frames received, 2 639 decoded, 50 141 datagrams, 54 979 319 bytes |

Received and decoded totals are identical (2 639 = 2 639), so no frame was seen
and not decoded over the run.

Before the client subscribed, the layer dropped 236 frames over the first four
seconds: it has no consumer until a client asks. That is startup behaviour, not
loss in the stream, and it is the only dropped-frame count in the run.

Quoted from the run:

```
INFO neshub: v4 host ready: one synthetic window, one client, no FEC and no audio
INFO neshub::v4::host: v4 client connected remote=59fb8cfa69
INFO nesvideo::v4: v4 stream assigned stream=1 codec="h264"
INFO nesvideo::v4: v4 counters received_fps=60 datagrams_per_s=1140 bytes_per_s=1250057 decoded_fps=59 submitted_fps=60 decoder_overwritten=0 decoder_discarded=0 decoder_channel_full=0 fec_shaped_dropped=0 ignored_datagrams=0 frames_total=60 datagrams_total=1140 bytes_total=1250057 decoded_total=59
INFO nescapture_layer::encode: pipeline ready — Some(H264) 1920x1080 @ 60FPS, CBR 10000 kbps -> /tmp/nestri-video.sock
INFO nescapture_layer::encode: cmd listener on /tmp/nescapture-cmd.sock
INFO nescapture_layer::encode: IDR requested by client
```

### Reading

- Frames were encoded at the target rate for every measured second and received
  and decoded at the same rate for every measured second, from the client's own
  counters rather than from a picture on screen. 19 datagrams per frame is what
  1080p H.264 at 10 Mbps and a 1126-byte payload budget gives.
- Received total equals decoded total (2 639 each) and per-second decoded never
  fell below 59, so nothing was stuck half-reassembled and the decoder was never
  behind. `decoder_overwritten` stays 0, so the presentation never dropped a
  frame the decoder had produced.
- Encode cost 2.83 ms p50 on the same GPU that decodes. Both numbers are
  contaminated by that contention, exactly as the Phase 0 baseline's were; a
  second machine is needed before either is a clean stage cost.

### What this run does not measure

- **End-to-end latency.** Plan 2A has no overlay and no clock probe; `nesvideo`
  carries no timing display. Nothing here is a glass-to-glass number.
- **Loss, queueing, relays.** Loopback with relays off: nothing here exercises
  FEC, rate control or recovery, which Plan 3 owns.
- **Datagrams lost in flight.** The client counts what it ignored and what it
  decoded; a datagram dropped by QUIC in flight moves neither count, and 2A has
  no delivery report. On loopback with no client-side gaps this is the expected
  case, not a measured one.

## 3. Run notes and deviations

1. **Compositor-output capture.** `nescope` draws with Vulkan, so the layer in
   that process captures `nescope`'s 1920×1080 output swapchain and reports it
   as synthetic window 1. Per-window capture of the game's own surface is Plan
   2B; the Phase 0 `vkcube` smoke test behaves the same way.
2. **The client must not run the layer.** `NESCAPTURE_ENABLE=1` is global to
   the environment and `nesvideo` is a Vulkan process. With the layer enabled
   for the client it captures its own window (800×600, and 3840×2160 when
   maximised), sends those frames to the hub's video socket — mixing them into
   window 1 — and competes for `/tmp/nescapture-cmd.sock` with the real
   encoder. An earlier attempt of this record did exactly that; its numbers are
   discarded and nothing in this file comes from it. The recorded run gives the
   client `DISABLE_NESCAPTURE=1`, verified by `grep -c nescapture client.log` =
   0.
3. **The ticket is a CLI argument.** `neshub --v4` prints `v4 ticket: nestri:…`;
   `nesvideo --v4` requires `--ticket`.
4. **The client still homes on a relay for discovery.** `V4Client::connect`
   binds the production `presets::N0` endpoint, so the client log shows it
   homing on `euc1-1.relay.n0.iroh.link`. The host runs `--relay none` and its
   ticket carries no relay URL, so the media path is direct loopback; the relay
   is discovery infrastructure, not the data path. `V4Client::connect_with`
   exists for a deployment that wants neither.

## 4. Acceptance verdict

| Plan 2A goal | verdict |
|---|---|
| one client, one window, on the new wire | met — tested in process and run for real |
| 1080p60 | met — 1920×1080, 60 encoded/s (46/46 windows) and 59–61 received, 59–60 decoded/s (44/44 windows) |
| no FEC, no audio | as designed; the run contradicts nothing |
| media never on the reliable stream | met — asserted on the wire, in both directions |
| a bitrate change touches no profile and no other stream | met — asserted in the e2e test against the host's command sink |
| measured latency split | **not met** — 2A has no clock probe or overlay; the number does not exist yet |

Plan 2B needs the clock probe and a delivery report (datagram loss the client
can see) before latency or path quality can be called measured.
