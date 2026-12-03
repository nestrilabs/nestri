# v4 Plan 2B — compositor buffers without compositing

**Status:** proposed, awaiting owner review.
**Owner decisions already made:** compositor buffers are the default source; the
implicit layer remains the fallback for windows the compositor cannot supply
completely; the client gets a multi-window catalog but presents one explicitly
selected window (multi-window presentation stays in Plan 3).

## Why this shape

2A proved the v4 wire, the layer path and a one-window client. It did not prove
the property the owner actually wants: a real window catalog, each window's
compositor buffer, and one encoder per client rather than one pre-encoded stream
shared by everyone.

nescope today is not a renderer. It is a headless Smithay compositor that keeps
a `Space<Window>` and presents frame callbacks; it never allocates GBM buffers or
draws a composition. That is the important fact for 2B. We do **not** need to
add a renderer to get the compositor's pixels: a window's committed buffer is
already a DMA-BUF that nescope can read from the client's `wl_buffer`. We can
export that buffer to `neshub` without compositing it.

The layer is process-wide and has no window identity. It remains useful for
windows the compositor cannot supply completely, but a per-window layer fallback
needs `vkCreate*Surface` interception and a `(pid, object id)` → `WindowId`
mapping. That is a separate executable slice, not a detail to hide inside the
compositor path.

## Scope

### 2B1 — catalog, compositor buffers, per-client encoders

- nescope publishes a real window catalog with stable `WindowId`s and metadata.
- nescope exports a window's current committed DMA-BUF, plus a readiness fence,
  only while neshub has asked for that window.
- neshub imports the buffer, selects `COMPOSITOR` as the source and creates one
  pixelforge encoder per `(client, window, codec, profile)`.
- `nesvideo --v4` lists the catalog and presents one selected window.
- The implicit layer is **not** a source for catalog windows in 2B1. A window
  with no complete compositor buffer is catalogued with `sources = NONE` and a
  subscription to it is refused with a typed error.

### 2B2 — layer fallback and source completeness

- Intercept `vkCreateWaylandSurfaceKHR`, `vkCreateXcbSurfaceKHR` and
  `vkCreateXlibSurfaceKHR` in `nescapture`.
- Map `(pid, wayland object id)` to the compositor's `WindowId`.
- Mark `sources = COMPOSITOR | LAYER` for windows with a mapped layer surface.
- Select the layer when the compositor has no fresh/complete buffer, or when
  the window is provably one full-surface swapchain and the layer is measured
  better; switch sources with a keyframe.
- A window with subsurfaces or popups keeps compositor capture, because the
  layer sees only the main swapchain.

2B2 is intentionally a separate plan. 2B1 ships a working real-window stream;
2B2 adds the fallback without making 2B1 untestable.

## System shape

```
nescope (headless Smithay)
  Space<Window> ── catalog metadata ──┐
  committed wl_buffer ── DMA-BUF + sync fd ──┐
                                             ▼
                                  window IPC (Unix seqpacket, SCM_RIGHTS)
                                             ▼
neshub
  catalog mirror ── HostSession::WindowOpened/Changed/Closed
  capture broker ── per-window request/ack, source selection
  pixelforge encoder pool ── one encoder per (client, window, profile)
                                             ▼
                                    v4 control + datagrams
                                             ▼
nesvideo
  one client core, multi-window catalog, one selected window
```

No component renders the composition. nescope reads a committed buffer; neshub
imports it; the encoder converts RGB to the codec's input format on the GPU.

## Window catalog contract

The wire already has `WindowInfo`, `WindowOpened`, `WindowChanged`,
`WindowClosed` and `PrimaryChanged`; 2B adds no new catalog message shapes. The
catalog is the authority for:

- `WindowId`: stable for the nescope session, never zero, never reused.
- title and app id where the protocol supplies one.
- role (`Regular`/`Dialog`/`Popup`), logical size, focused, fullscreen.
- `primary`: focus-derived hint; the host may change it without reconnecting.
- `sources`: `COMPOSITOR` in 2B1; `COMPOSITOR | LAYER` only in 2B2.
- `has_overlays`: true when the window has mapped subsurfaces in 2B1. Popup
  tracking is 2B2; nescope does not register a `PopupManager` yet, so 2B1 must
  not claim popup overlay detection. X11 override-redirect windows are separate
  uncatalogued windows in 2B1.

The host must not auto-subscribe catalog entries. Opening `nesvideo --v4`
without `--window` selects the primary hint; an explicit `--window <id>` wins.
A catalog with no primary leaves the client in a list/no-selection state.

## Window IPC

One `SOCK_SEQPACKET` Unix socket, nescope dials out to `neshub` (the same
direction as the input IPC). Every message is one datagram:

```
magic u32       "N4W1"
version u16     1
kind u8         CatalogOpened | CatalogChanged | CatalogClosed | PrimaryChanged
                | BufferRequest | BufferCancel | BufferFrame | BufferAck
flags u8
body_len u32
reserved u32    must be zero
body
```

Control bodies carry the same fields as `WindowInfo` and use UTF-8 strings.
`BufferFrame` carries the window id, a per-window frame sequence, width, height,
DRM fourcc, modifier, plane count and per-plane offset/stride. Its ancillary
data is `SCM_RIGHTS` with the DMA-BUF plane fds followed by one **mandatory**
sync fd. `BufferRequest`/`BufferCancel` are host → compositor; `BufferAck` is
compositor → host? **No:** the host acknowledges a frame after every subscribed
encoder has finished reading it, so `BufferAck` is neshub → nescope.

The compositor holds the renderer `Buffer` (an `Arc<InnerBuffer>` clone, not a raw
`wl_buffer`) that produced a `BufferFrame` until the matching `BufferAck`
arrives. Keeping that clone alive is what defers `wl_buffer.release`; a bare
`WlBuffer` clone does not. Without an ack nescope exports no newer frame for that
window; this is backpressure, not a timer. A window with no subscribers gets an
immediate ack. A dead hub clears every request and hold.

### Readiness

A dmabuf being committed does not mean its GPU writes have completed. Each
`BufferFrame` carries a `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` read fence. The hub
polls that fd in the encoder worker before importing/encoding; a window whose
buffer cannot produce a fence is not a compositor source, and a subscription to
it is refused with `CAPTURE_UNAVAILABLE` at subscribe time. No unfenced
`BufferFrame` exists on this wire. This is the only synchronization rule in 2B1.
No CPU copy is made.

## Source selection

2B1 has one source:

| condition | source | result |
|---|---|---|
| current committed dmabuf, no overlays, fence available | `COMPOSITOR` | encode |
| no buffer, stale buffer, no fence, or overlays | `NONE` | catalog entry stays; subscribe refused with `CAPTURE_UNAVAILABLE` |
| window closes | — | catalog close, sessions retired |

2B2 adds `LAYER` and the completeness table from the v4 design. The source is
chosen per window, never per client. A client cannot ask for a source.

A source switch always starts the new source with a keyframe and retires the
old source's frame sequence; a client must never decode a delta from the new
source against a reference from the old one.

## Encoder pool

The existing `nessession::EncoderFactory` boundary is right; 2B implements a
`PixelforgeFactory` in neshub.

- One pixelforge `VideoContext` per host process/render device; one encoder per
  `(client, window, codec, profile)`.
- Profile check: codec, width, height, fps, bit depth, chroma must match the
  imported buffer and the negotiated profile. A mismatch is
  `ENCODER_REFUSED`; no fallback codec.
- Input: import the compositor dmabuf as a Vulkan image with
  `VK_EXT_external_memory_dma_buf` and `VK_EXT_image_drm_format_modifier`; if
  the device cannot import that modifier, refuse the window rather than copy it
  through the CPU.
- Conversion: pixelforge's `ColorConverter` (or RGB-input encode, where the
  driver supports it) turns BGRA/XRGB into the encoder's YUV input.
- Keyframes: request one at session creation, after a source switch, and on a
  client `RequestKeyframe`; gate the first encoded frame on a keyframe exactly
  as 2A does.
- Bitrate: per session; `set_bitrate_kbps` changes only that encoder.
- Budget: a configured `max_encoders`; a refusal is
  `ENCODER_BUDGET_EXHAUSTED`, never a shared session.

The pre-encoded `PreEncodedFactory` stays in the tree for the 2A layer slice and
2B2 fallback. 2B1's catalog windows do not use it.

## Client

`nesvideo --v4` gains:

```
--window <id>       select one catalog window; default: the primary hint
--list-windows      print the catalog and exit
```

The client core receives every `WindowOpened`/`Changed`/`Closed`; it subscribes
only to the selected window. It does not auto-subscribe. Closing the selected
window closes the presentation window (or returns to the list when a future
multi-window UI exists). There is still one decoded stream and one presentation
surface in 2B.

## Failure cases

- **No current buffer**: keep the catalog entry; subscribe returns
  `CAPTURE_UNAVAILABLE`; the client window stays open and can retry.
- **Window closes**: `WindowClosed`, all sessions for it retired, client closes
  its selected stream.
- **Fence never signals**: drop the frame and count it; after a bounded number
  of missed frames, mark the window `NONE` and stop encoding. No timer changes
  bitrate or profile.
- **Import fails**: log once per window/modifier; mark `NONE`; do not fall back
  to another codec or a CPU copy.
- **Encoder fails**: the existing session recovery rules apply — recreate once,
  then retire with one typed error.
- **Compositor IPC disconnect**: catalog closes all windows; existing sessions
  are retired; the hub stays alive for a reconnect.
- **Second client**: out of scope for 2B1's acceptance run but the encoder pool
  is keyed per client, so it is not a shared-session design.

## Acceptance

- Unit: catalog state machine (open/change/close, stable IDs), IPC framing and
  fd passing, profile validation, source eligibility, encoder factory budget,
  per-client isolation.
- Integration: a real nescope with two windows (one Vulkan, one compositor/SHM
  or X11), a real neshub and a real `nesvideo --v4 --window <id>`; assert the
  catalog has two entries, only the selected window is subscribed, and the
  received bytes are the window's committed buffer.
- Encoder: two clients with different codecs/profiles on one window get two
  independent sessions; one client's bitrate change does not alter the other.
- Baseline: one run, 1080p60, compositor buffer on the same GPU, record encoded
  and decoded/received counters and whether the path is actually zero-copy.
  Latency remains unmeasured in 2B1.
- 2B2 integration: a window forced to exclusive fullscreen/no compositor buffer
  switches to layer capture with a keyframe and keeps the session.

## Risks and open items

1. **DMA-BUF sync**: if `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` is unavailable, the
   compositor source is refused. This is deliberate; importing an unfenced
   buffer would be a visible tearing/corruption bug.
2. **Pixelforge input**: `Encoder::encode_after` takes a `vk::Image` and a
   pixelforge `TimelinePoint`, not an external sync fd. The plan's first task
   must prove an imported image + fence-wait path through `encode`; if that API
   cannot express it, the fallback is a GPU copy into a pixelforge input image,
   not a CPU copy.
3. **XWayland**: XWayland windows may be one surface with a composited cursor;
   cursor is not part of the window buffer. The client cursor remains a separate
   input concern, as in 2A.
4. **Window IDs across nescope restart**: IDs are stable only for one nescope
   session; a restart is a new catalog and clients reconnect.
5. **2B2 mapping**: layer surface creation interception is separate; do not
   claim per-window layer fallback until the mapping test exists.

## Implementation slices

**2B1 tasks (plan to be written):**

1. nescope catalog state and stable IDs (no pixels).
2. nescope window IPC metadata + request/ack.
3. nescope committed-buffer export + sync fd + `wl_buffer` hold.
4. neshub catalog mirror → `HostSession` and catalog events.
5. neshub capture broker + `PixelforgeFactory` input import.
6. per-client encoder pool, profile validation, keyframe/bitrate.
7. client catalog + `--window` selection, one-window presentation.
8. end-to-end two-window acceptance and docs.

**2B2 tasks:** layer surface interception, `(pid, object id)` mapping, source
completeness selection, source-switch keyframe, exclusive-fullscreen test.
