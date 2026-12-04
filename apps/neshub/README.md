## neshub

One connection out of the box.

Everything inside the guest that produces or consumes a stream talks to neshub
over a Unix socket. neshub muxes it all into a single [iroh](https://www.iroh.computer)
QUIC endpoint and fans client input back the other way. A client dials that
endpoint with a *ticket* and gets video, audio, cursor and stats on it.

### The sockets

| socket | default | direction | carries |
| --- | --- | --- | --- |
| `--video-ipc` | `/tmp/nestri-video.sock` | nescapture → neshub | encoded video frames |
| `--audio-ipc` | `/tmp/nestri-audio.sock` | neswire → neshub | Opus packets |
| `--input-ipc` | `/tmp/nestri-input.sock` | neshub ↔ nescope | input out, cursor and stats back |
| `--stats-ipc` | `/tmp/nestri-stats.sock` | nescapture → neshub | encoder stats |
| `--screenshot-ipc` | `/tmp/nestri-screenshot.sock` | neshub → nescope | a picture of the screen, on request |
| `--ticket-ipc` | `/tmp/nestri-ticket.sock` | neshub → nesinit | the ticket, once |
| — | `/tmp/nescapture-cmd.sock` | neshub → nescapture | IDR requests, encode settings |

neshub is the listener on every one of them and the other side dials in. That
is deliberate: it removes the startup ordering problem entirely, since a
producer that is not running yet simply has not connected yet.

### The ticket

```
nestri:<base64 of {endpoint_addr, stream_name}>
```

Generated once per boot, when the endpoint binds. It is served on a socket
rather than printed because stdout here is a log file inside a virtual machine
and the person who needs it is outside one — `nesinit` reads it and carries it
to the host.

### What it does not do

neshub does not start the payload, know its name, or decide when the box is
finished — `nesinit` owns all three, and shuts the VM down around this process.
The same neshub binary serves a game, a desktop, or anything else that draws to
`nescope`, because it never learns which one it is looking at.

### Running it

```bash
cargo run --bin neshub                    # every socket at its default
cargo run --bin neshub -- --relay none    # direct connections only
RUST_LOG=neshub=debug cargo run --bin neshub
```

### v4 mode (Plan 2A / 2B1 / 2B2)

`--v4` is a separate, opt-in slice: video on v4 datagrams and control on
`ALPN_V4`. It does not speak the v2 wire. It serves several clients at once:
each accepted connection gets its own client id, control task and media queue,
and one client leaving or misbehaving closes that connection only. A failed
handshake is refused without touching the others.

The default `--v4` host is Plan 2B1 plus the 2B2 layer fallback: it mirrors
`nescope`'s window catalog, captures each subscribed window's committed DMA-BUF
when the compositor can supply one, and carries the client's already-encoded
layer frames when it cannot.

```bash
cargo run --bin neshub -- --v4 --relay none --window-ipc "$XDG_RUNTIME_DIR/nestri-window.sock"
```

| flag | default | meaning |
| --- | --- | --- |
| `--window-ipc` | `$XDG_RUNTIME_DIR/nestri-window.sock` (`/tmp` fallback) | where nescope dials in to publish its catalog and export buffers |
| `--video-ipc` | `NESCAPTURE_IPC_PATH`, else `/tmp/nestri-video.sock` | where nescapture dials in with layer-encoded frames; the hub binds it `0600` with `SO_PASSCRED` |
| `--max-encoders` | 8 | pixelforge encoders the process may hold at once; `0` is refused |
| `--max-bitrate` (`--max-bitrate-kbps`) | 4000 | the stream peak; a profile above it is refused at create, `0` is refused |
| `--layer-capture` | off | serve the Plan 2A synthetic layer window instead of the compositor catalog |

What the host does, per event:

- `WindowOpened/Changed/Closed/PrimaryChanged` from nescope update `HostSession`
  and are broadcast to every client; the catalog's width/height become the
  committed buffer's pixel size when one arrives.
- A client `Subscribe` requests that window's buffers (`BufferRequest`) only;
  the last `Unsubscribe` cancels it. There is no auto-request of the catalog.
- A `BufferFrame` is imported on the process's one `VideoContext` (DMA-BUF →
  `VkImage`), handed to the sessions, and only then acknowledged with
  `BufferAck`. A failed import emits no media, is counted and logged, and is
  still acknowledged so nescope's held `wl_buffer` is released.
- A subscribe to a window with `sources = 0x00` is refused with
  `CAPTURE_UNAVAILABLE` before any session is created. `wl_shm` windows (e.g.
  `foot`) are catalogued this way.
- One pixelforge encoder per `(client, window, codec, profile)`. A profile that
  disagrees with the imported picture, exceeds the bitrate ceiling or exceeds
  the encoder budget is refused; bitrate changes touch one encoder.

A hub with no compositor is not broken: it binds the socket and serves an empty
catalog until nescope connects. A compositor restart clears the mirror and the
frame store before the new catalog is accepted.

### Input leases and control (Plan 3B)

Every v4 connection starts as a **viewer**. One connection at a time holds a
per-window input lease; a key, pointer button or scroll from any other
connection is answered with `InputRejected` (`NO_LEASE` or `NOT_CONTROLLER`)
and never reaches the input IPC. The lease table is pure and clock-free: the
host ticks it once a second, so grace, pending expiry and idle release are the
same on every run.

- A request that finds no controller is granted after a three-second grace
  (`GRACE_TICKS = 3`), so a second viewer can ask in time.
- A request to a controller is relayed; the controller's `ControlDecision`
  accepts (lease moves) or declines (`DECLINED`). An unanswered request expires
  after fifteen seconds (`PENDING_TTL_TICKS`) with `TIMEOUT`.
- A controller that sends no input for fifteen minutes (`DEFAULT_IDLE_TICKS =
  900`) is released with `CONTROL_RELEASE_TIMEOUT`.
- A disconnect releases that connection's lease and its held keys/buttons, and
  only those: another connection's held input is untouched. The release is
  seen when the transport notices the disconnect, not at the instant the peer
  process dies.
- While the controller holds a pointer button, an accept is refused
  `DRAG_HELD`; the request stays pending so the controller can accept after the
  button-up.
- `CursorPresence` is display, not input: a viewer sends it too, the host
  relays the latest position to the other viewers of that window (never the
  sender), and refuses it for a window the sender does not watch.

Keys carry an `InputMode`. Logical mode sends the XKB keysym the client's
layout labels; nescope resolves it to a host keycode. Physical mode sends the
USB HID usage of the key's position; nescope translates the usage to an evdev
keycode, so injection never depends on the host layout. The host does not
rewrite either field: the client's `--input-mode` is the authority.

See [docs/v4-plan3b-acceptance.md](../../docs/v4-plan3b-acceptance.md).

### Layer fallback and source switch (Plan 2B2)

The catalog's `sources` is a bit set: `0x01` is a committed compositor DMA-BUF,
`0x02` is the `nescapture` layer inside the client, `0x03` advertises both. The
hub selects exactly one producer per window:

- `COMPOSITOR` whenever its bit is set — its buffer contains the whole window,
  overlays included, and its pixelforge encoder is made for the client's
  profile;
- `LAYER` only when it is the sole source and the window has no overlays. The
  layer's frames are already encoded, so the session is a `PreEncodedFactory`
  slot, not a second encoder.

The layer's frames arrive on `--video-ipc` (or `NESCAPTURE_IPC_PATH` when the
flag is unset). That socket is `0600` and read with `SO_PASSCRED` + `recvmsg`:
the sender pid comes from `SCM_CREDENTIALS`, never from the datagram, and a
datagram from another uid or without credentials is dropped and counted. The
compositor's `LayerStream { window, pid, format }` is what maps that pid to a
`WindowId`; a frame from an unbound pid is dropped, not guessed at. The format
also registers a per-window `(codec, picture)` entry before a subscription can
select the layer, and a profile that disagrees with it is refused before
`StreamAssigned`. A selected `LAYER` with no registered entry is
`CAPTURE_UNAVAILABLE` (after one `BufferRequest`, which re-sends the binding, so
a lost `LayerStream` can heal).

When the selected source changes, the hub:

1. writes one `CAPTURE_UNAVAILABLE` per watching client **before** the catalog
   broadcast — the in-tree client ignores a `WindowChanged` while its local
   subscription still exists, so the reverse order would stall the switch;
2. retires only that window's sessions and removes its stored frame and layer
   slot; the next `Subscribe` creates the other branch;
3. drops the asked-for window with one `BufferCancel` when the last session
   leaves, and sends one `BufferRequest` when the client re-subscribes; nescope
   only receives both, and re-sends its `LayerStream` pid binding on the
   request;
4. starts the new session with `awaiting_keyframe = true`: the layer branch
   forwards `request_keyframe` to the capture process, the compositor branch
   asks its pixelforge encoder for an IDR, and no delta is emitted until an
   independently decodable picture arrives.

A layer frame for a compositor-selected window is dropped without being
published; a compositor frame for a layer-selected window is dropped but still
acked, because nescope holds that `wl_buffer`. The layer path carries one
shared encoded stream per window: its codec, picture and bitrate are the
capture process's, not the client's. Per-client layer encode isolation is not
claimed in 2B2.

See [docs/v4-plan2b2.md](../../docs/v4-plan2b2.md) and
[docs/v4-plan2b2-acceptance.md](../../docs/v4-plan2b2-acceptance.md).

See [docs/v4-plan2b1.md](../../docs/v4-plan2b1.md) and the runbook and recorded
numbers in
[docs/v4-plan2b1-acceptance.md](../../docs/v4-plan2b1-acceptance.md).
