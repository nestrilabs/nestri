# v4 streaming core design — multi-window, new wire, measured adaptation

**Status: design for team review. No product code written for this scope.**
Work tree: `/mnt/INSTANCES/DEV/nestri/v4-core`, branch `v4-core`.

This supersedes `2026-12-02-v4-core-design.md` for scope and wire design. The
Phase 0 baseline and the imported client remain valid.

## Intent and why

v4 must stream more than one game window. A session may be a game, a launcher,
a Blender viewport, a video editor, or several of those at once. The host
captures the windows' own buffers and encodes them; it never renders a
composition just to capture it. A weak client must not lower the stream for
everyone else.

The v2 stack proved the decode/present path and produced a measured baseline.
The v3 stack proved per-window capture and per-window streams. v4 combines
those, with a new wire and a controller built only from measured data.

## Owner decisions

1. **Capture:** hybrid. Compositor window buffers are the default; the implicit
   layer is the fallback for windows the compositor cannot supply completely.
   Never render the composition to capture it.
2. **Window model:** one session is a set of windows. Single-window use is a
   client subscription policy, not a separate session type or client.
3. **Capture source:** chosen per window by completeness, not by API.
   Compositor-first; implicit layer when the compositor has no fresh, complete
   buffer (for example exclusive fullscreen/direct scanout), or when the window
   is provably one full-surface swapchain and the layer path is measured better.
4. **Client:** one streaming core, two presentation modes. Single-window mode
   subscribes to one window; multi-window mode subscribes to several and opens
   native windows. Separate frontends may sit on the same core; the transport,
   decode, audio and feedback code is never duplicated.
5. **Wire:** clean break from v2 and v3. Extensible descriptors and message
   envelopes; codec and FEC implementations are IDs plus opaque configuration,
   not assumptions in the framing.
6. **Fan-out:** 2–4 concurrent clients for the first v4 core. Clients may
   subscribe to different windows independently. Each client negotiates a fixed
   profile once — codec, depth, chroma, resolution and FPS — and that profile
   stays for the session. Only the bitrate target adapts, in steps. Encoders are
   shared by clients on the same window, profile and bitrate level. One client's
   degradation must not move another client's stream.
7. **Rate control:** measured feedback only. No wall-clock ratchet, no sawtooth,
   no probe just to satisfy a timer. Decisions consume sample records.
8. **FEC:** Reed-Solomon is the first video FEC implementation. Dynamic parity
   from measured loss and burst length; zero parity at zero loss. Keyframes and
   deltas both travel on datagrams.
9. **Audio:** 48 kHz Opus is the first implementation. Opus in-band FEC plus
   local PLC. Never send the same audio packet twice. Audio is never synced to
   video. Speaker layouts: stereo, 5.1 and 7.1 to start.
10. **Codec/FEC independence:** the wire carries `codec_id`, `fec_scheme_id`,
    channel layout and opaque config blocks. A later codec or FEC replaces the
    implementation without changing the envelope.
11. **Scope:** streaming core only. No accounts, fleet management, billing or
    control plane.
12. **Dependency:** iroh 1.5.0.

## Goals

- One client, one window, 1080p60 on a LAN, with audio and input, on the new
  wire.
- Two to four clients with independent window subscriptions, sharing encoders
  only when they are on the same window, profile and bitrate level.
- A window can move between compositor and implicit-layer capture without
  reconnecting the client.
- A client can be moved to a lower bitrate level without changing its
  resolution, FPS or codec, and without changing any other client's stream.
- On a path with no loss and sub-10 ms RTT, FEC is zero and added latency is
  negligible. On a 200 ms RTT path with heavy loss, the stream stays usable and
  recovers from loss without waiting for a retransmit round trip.
- The wire can add a codec, an FEC scheme, a speaker layout or a message type
  without a version bump that invalidates existing fields.

## Non-goals

- Windows, macOS or mobile clients in this phase.
- HDR beyond the colour path already imported, until the 4K phase.
- Browser or web clients.
- Per-client transcoding of arbitrary codecs on the CPU.
- More than four concurrent clients in the first cut.
- Compatibility shims for v2 or v3.

## Anti-goals

- One global bitrate lowered by the worst client.
- A shared encode session's target lowered by one member's samples.
- A client automatically rejoining a shared session after being forked out.
- A timer changing bitrate, FEC, encode-session profile or window selection.
- A reliable stream used for video or audio media.
- Duplicating an audio packet "just in case".
- Rendering the compositor canvas to capture it.
- Treating "uses Vulkan" as proof that the swapchain is the whole window.

## System shape

```
compositor (nescope)
  window catalog, committed DMA-BUF buffers, input/focus
        │  IPC: catalog + buffers + events
        ▼
capture broker (in neshub or a small host service)
  chooses source per window
  compositor buffer  ── direct DMA-BUF ──┐
  implicit layer    ── swapchain ───────┤
                                        ▼
                                  encoder pool
                         (window × codec × profile × bitrate level)
                                        │
                                  FEC + pacing
                                        │
                                  neshub / iroh
                                        │
                 ┌──────────────────────┼──────────────────────┐
                 ▼                      ▼                      ▼
              client A               client B               client C
           core + view            core + view            core + view
```

The host has one window catalog and one capture broker. The broker does not
composite. It selects a source for each window and hands frames to the encoder
pool. The encoder pool owns one encoder per
`(window, codec, profile, bitrate level)` and encodes only windows that at least
one client subscribes to. `neshub` owns the clients' connections, bitrate-level
assignments, per-client FEC and the reliable control channel.

## Window catalog and capture

### Catalog

The compositor is the authority on window identity and metadata:

- `WindowId` (stable for the session; never a raw pointer).
- title, app id/PID where available, role/dialog/parent.
- logical size, scale, placement, stack order.
- whether the window is focused, fullscreen, minimised, or the compositor's
  current `primary` candidate.
- available capture sources: compositor buffer, implicit layer, or both.
- for compositor capture: whether a current buffer exists and whether the
  window has subsurfaces/popups, so the source's completeness is known.

The catalog is published to clients on the reliable control channel. It is a
hint for selection and a source of titles; pixels never travel on it.

### Source selection

Compositor-first by default. A window uses its compositor buffer when that
buffer is current and represents the whole window. The implicit layer is the
fallback when:

- the compositor has no current buffer (exclusive fullscreen/direct scanout),
- the compositor buffer is stale or incomplete for the window, or
- the window is provably a single full-surface swapchain and the layer path is
  measured better for that window.

A window with subsurfaces, popups or browser-backed overlays uses compositor
capture even if its main surface is Vulkan. Blender's viewport and a game's CEF
overlay are the reference cases. The broker must not infer "Vulkan window means
layer capture".

The implicit layer needs one new capability: it intercepts surface creation
(`vkCreateWaylandSurfaceKHR`, `vkCreateXcbSurfaceKHR`, `vkCreateXlibSurfaceKHR`)
and reports `(surface, swapchain, size, format)` so the broker can map a
swapchain to the compositor's `WindowId`. A swapchain with no mapping cannot be
addressed as a window stream and is not used.

A source switch is allowed at any time. The new source starts with a keyframe;
the old source's last frame and the new source's first frame are ordered by the
window's frame sequence, and the client keeps the old picture until the keyframe
arrives.

### Capture rules

- Capture at the window's committed-buffer rate; do not add a compositor
  repaint.
- Preserve the window's own damage/commit information where the source has it.
- Never copy to CPU. Both sources must yield a GPU-importable buffer or image.
- A window that is minimised or has no buffer is not encoded; the catalog says
  why. Its last frame remains on the client until a new one arrives.
- Input and focus are per window. The primary hint follows focus/role changes
  on the host; a client may follow it or pin a window.

## Wire

### Envelope and extensibility

All control messages use one envelope:

```
type: u16        message type, nonzero
flags: u16       bit 0 = request, bit 1 = response, others reserved
length: u32      body length
body: TLV list
```

Every body is a list of `tag: u16, length: u16, value` entries. Unknown tags
are skipped. Unknown message types are ignored unless the message is a response
to a request the receiver made, in which case the request fails explicitly.
A message may carry a `required_features` TLV; a peer that does not know a
required feature fails the request rather than guessing.

The handshake negotiates a wire version and a feature set. Unknown optional
features are not enabled. A later codec, FEC scheme, speaker layout or message
is a new ID, never a reinterpretation of an old field.

Media datagrams use a compact fixed base header plus an optional extension:

```
version: u8
kind: u8             video | audio
flags: u8            keyframe | fec_data | fec_repair | extension_present
stream_id: u16       per-window or audio stream
frame_seq: u32
packet_index: u16
packet_count: u16
sent_us: u64
ext_len: u16         zero when no extension
[extensions: same TLV list]
payload
```

Codec, depth, chroma, resolution and FEC parameters are stream descriptors on
the control channel, not repeated in every packet. The extension area carries
only per-packet needs, such as an FEC group id or a capture timestamp.

### Control channel

One reliable bidirectional QUIC stream carries:

- handshake: version, features, client capabilities, window catalog request.
- window catalog updates: opened, changed, closed, primary changed.
- subscriptions: subscribe/unsubscribe to `WindowId`, with the client's chosen
  presentation and maximum decode capability.
- stream descriptors: video codec/config, audio codec/config, FEC scheme/params.
- input events, targeted by `WindowId`; key and button releases are delivered
  reliably.
- receiver reports and bitrate requests (never profile changes).
- clock probe (four timestamps) for one-way latency bounds.

Stats use the same reliable stream as structured sample messages. No media
payload is ever placed on a reliable stream.

### Audio

There is one logical audio mix per session, not one per window. The host may
encode that mix more than once: one stream per `(codec, layout, bitrate)` that
at least one client needs. Clients with the same layout share the encoded
stream. The stream descriptor says:

```
codec_id: u16            Opus = 1
sample_rate: u32         48000
channels: u8
layout: u16              stereo = 1, 5.1 = 2, 7.1 = 3, ...
frame_duration_us: u32
config: TLV              codec-specific, opaque to the wire
fec: TLV                 in-band FEC enabled and expected loss
```

The client reports its device layout and maximum channels. The host encodes a
stream for that layout when supported; if not, it selects the nearest supported
layout and says so. No silent downmix. Opus mapping family and channel mapping
live in the codec config TLV, so a later codec is a new `codec_id` and config.

Audio packets carry a stream position (sample index) and frame sequence. The
receiver uses in-band FEC for the previous packet, then PLC for whatever is
still missing. It never waits for a retransmit and never requests a duplicate
audio packet.

### Video

A video stream is one `(window, codec, profile, bitrate level)`. Its descriptor
carries codec id, profile, bit depth, chroma, coded size, FPS, bitrate level,
FEC scheme and parameters.
Every frame is a datagram sequence, keyframes included. There is no reliable
keyframe stream.

Keyframes and deltas share the same packetisation. A keyframe is protected by
the same FEC mechanism as a delta; its larger size is handled by more repair
packets, not by a different transport.

### FEC

FEC is per client and per frame:

- The encoder produces `K` data packets for a frame.
- The client's current loss/burst estimate selects `R` repair packets.
- Repair packets are computed with the FEC scheme named in the stream
  descriptor; Reed-Solomon is the first implementation.
- `R = 0` when the measured loss is zero.
- The repair packets are client-specific; data packets are shared by clients on
  the same stream.
- A frame's FEC group is identified in the packet extension, so repair packets
  can arrive in any order.
- The FEC overhead is included when deciding which bitrate level a client can
  sustain.

There is no startup probe. The first frames are unprotected; the first measured
loss raises FEC for following frames. A lost keyframe is recovered by a new
keyframe request, not by a retransmit of every fragment.

## Multi-client encode sessions

An encode session is one concrete encoder instance. Its profile is fixed for
the session's life:

```
session_id
window_id
codec_id, bit depth, chroma
width, height
fps
current_bitrate
```

A client negotiates its profile once: the highest codec, resolution, FPS and
depth both ends support. That profile does not change for the session. Only the
bitrate target moves.

The host looks for an existing session on the same window whose codec, profile
and current bitrate match the client's request:

- **Match:** attach the client to that session.
- **No match:** create a new encode session for that client.
- **Hardware limit:** refuse the subscription with a typed error. Never attach
  a client to a codec or profile it cannot decode, and never change an existing
  session's profile to make room.

A session with one subscriber is dedicated: its bitrate retunes from that
client's samples. When a second compatible client joins at the same target, the
session becomes shared and its current target is frozen. From then on it is not
an input to any one member's controller: a client that cannot sustain it is
moved out, not accommodated by lowering the shared target. Shared-session
bitrate can only be renegotiated explicitly by all of its clients; it never
moves automatically.

When a member of a shared session cannot sustain the shared target, the host
creates a dedicated session for that client at a lower bitrate and pins the
client there. The shared session and every other member are untouched. A
dedicated session retunes its own bitrate from its client's samples; if its path
improves it may raise that bitrate in place, but it does not automatically
rejoin a shared session. Rejoining requires a new explicit subscription or
negotiation, so a flapping path cannot create a fork/rejoin loop.

The same rule covers relayed clients. If iroh cannot punch through NAT and the
client is on a bandwidth-limited public relay, that client gets its own session
sized to the relay. Direct-P2P clients keep the shared session and its target.
Relay status is an input to session assignment, never a reason to lower a
shared session for clients that are not on the relay.

When a client joins, the host starts it at the bitrate the client proposed
during negotiation, provided a compatible session can be created or joined.
This is plain negotiation, not a probe, and there is no cold-start-at-the-lowest
step. The first samples may move a dedicated session's bitrate, but they never
change resolution, FPS or codec, and they never change a shared session's
target.

The controller consumes per-client samples:

- delivered bytes and packets per stream,
- lost and repaired packets,
- one-way queue delay and its spread,
- RTT and path changes,
- decode/present capacity reported by the client.

For a dedicated session, a bitrate change requires evidence from that client's
own samples. For a shared session, the same samples are used only to decide
whether that client still belongs in the session; they do not alter the shared
target. There is no timer that promotes or demotes a client. A promotion needs
enough delivered payload to prove the higher target is sustainable; a reduction
happens when the current target is not being delivered or queue delay is
persistently above the path's measured baseline. The exact sample counts and
margins are builder decisions; they are expressed in packets, frames and bytes,
not seconds.

Audio has no bitrate ladder: one encoder per `(codec, layout, bitrate)`, shared
by all clients that use it. Its bitrate is small enough that per-client
isolation is not worth a second encode.

## Client core and presentation

One `nesclient` core owns:

- connection, handshake, control stream and datagrams,
- window catalog and subscriptions,
- per-window decode and frame reassembly,
- audio decode/playout,
- input targeting and focus,
- feedback and clock probes.

The core exposes a window stream as decoded frames plus metadata. It does not
know whether the host used the compositor or the layer.

Two presentation policies sit on top:

- **Single-window:** subscribe to one `WindowId`; present it fullscreen. Follow
  the host's `primary` hint or pin a window. This is the v2-like mode.
- **Multi-window:** subscribe to several windows; each is a native client window
  or a region in one client canvas, as the frontend chooses.

A thin client is the same core with a lower capability profile: it may decode
only one window, at a lower bitrate, with VA-API instead of Vulkan Video. It is
not
a separate protocol path.

## Error and edge cases

- **Capture source disappears:** switch to the other source if available;
  otherwise mark the window stale and stop encoding it. The client keeps the
  last frame.
- **Window closes:** catalog close event; unsubscribe all clients; destroy its
  encoders when the last subscriber leaves.
- **Encode session fails:** recreate the same profile for the clients attached;
  never switch their codec, resolution or FPS. If no replacement can be made,
  fail those clients explicitly; do not move them onto an incompatible session.
- **Encoder budget exhausted:** refuse new subscriptions with a typed error
  naming the cap; do not silently change an existing client's profile or
  bitrate.
- **Client cannot decode the assigned codec:** choose the highest common codec
  from its capability set; do not send an undecodable stream.
- **Audio layout unsupported:** select the nearest supported layout and report
  the choice; never silently encode a different channel count.
- **Path changes:** reset delay/FEC baselines for that client only; do not reset
  other clients or the shared encoders.
- **Encoder budget exhausted:** refuse new subscriptions with a typed error
  naming the cap; do not silently lower an existing client.
- **Window has overlays:** compositor capture; never layer capture of the
  viewport alone.
- **Layer surface cannot be mapped to a window:** use compositor capture; a
  layer stream without a `WindowId` is not sent.
- **No current frame:** do not send a duplicate of the last frame as if it were
  new; the client keeps its own last picture.

## Testing and acceptance

Unit and loopback:

- Wire envelope/TLV round trips, unknown-tag skipping, required-feature failure.
- Window catalog state machine and subscription transitions.
- Encode-session matching and reuse from synthetic client profiles, including
  an AV1 client and an H.264-only client on the same window; one bad client and
  two good clients.
- FEC encode/repair under deterministic loss patterns; zero loss yields zero
  repair packets.
- Audio layout negotiation and FEC/PLC fallback.

Integration:

- Compose one Vulkan game window and one compositor window; capture both;
  switch the game to exclusive fullscreen and back.
- Blender-like case: Vulkan viewport plus separate GUI; verify compositor
  capture includes both and layer capture is not selected.
- Two to four clients, independent window sets, one client under induced loss;
  verify the others' sessions, bitrate and FEC do not change.
- A client moved to a dedicated session does not rejoin the shared session when
  its path improves; its dedicated bitrate rises instead.
- A relayed client on a limited public relay gets a dedicated session while
  direct-P2P clients keep the shared target.
- H.264/H.265/AV1, 8/10-bit, 720p–4K, 60/120 fps as negotiated.
- LAN with 0% loss and sub-10 ms RTT: FEC zero, no added buffering.
- 200 ms RTT with bursty loss: stream remains decodable, FEC reacts from measured
  loss, no wall-clock ramp.
- Client joins/leaves mid-session; encoder refcounts and keyframes behave.

Acceptance for the first v4 cut: one client, one window, 1080p60, on the new
wire, with a measured latency split and no regression against the Phase 0
baseline beyond the stated shared-GPU caveat. Multi-window and multi-client
follow in the same phase, not as a rewrite.

## Alternatives considered

| Choice | Alternatives | Why this one |
|---|---|---|
| Client shape | Two clients; one core + modes; one core + frontends | Two implementations diverge in transport, FEC and feedback. One core preserves one protocol and one measurement model. Frontends remain packaging. |
| Capture source | Always compositor; always layer; Vulkan means layer | Always compositor misses exclusive/fullscreen; always layer misses GUI/overlays. Per-window completeness is the only rule that covers Blender, CEF and games. |
| Fan-out | Global worst-client bitrate; one encoder per window; per-client sessions only on mismatch | Global worst punishes good clients. One encoder per window blocks a client whose codec differs. Reuse on exact compatibility, otherwise a separate session; the profile stays fixed. |
| Wire encoding | Protobuf/JSON; fixed structs; TLV | Schema dependencies and fixed structs both make additive change expensive. A compact TLV envelope keeps unknown fields skippable and codecs/FEC opaque. |
| FEC | XOR parity; fountain code; Reed-Solomon | XOR repairs one loss per group; fountain codes add latency/decoder complexity. RS repairs multiple losses per frame and is well understood; the scheme id keeps the door open. |

## Open for team review

- Bitrate ladder and target ranges, initial bitrate negotiation, and the maximum
  number of concurrent encode sessions. These are hardware- and product-dependent.
- How a shared session's bitrate is explicitly renegotiated by all its clients,
  and whether that ever replaces the session without a visible stall.
- The sample counts and margins that promote/demote a client. They must be
  evidence-based and expressed without wall-clock timers.
- How the compositor reports "the buffer covers the whole window", including
  subsurfaces and popups, and how the layer reports its surface mapping.
- Whether the host or the client owns the `primary` window choice when both
  have an opinion. The current rule is host hint, client override.
- The first supported audio layout fallback policy when the client's device has
  more channels than the host can mix.
- Whether the first cut supports 4K120 on one client or only as a negotiated
  profile that a single client can reach.
