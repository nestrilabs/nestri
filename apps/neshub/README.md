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

### v4 mode (Plan 2A / 2B1)

`--v4` is a separate, opt-in slice: one client, video on v4 datagrams and
control on `ALPN_V4`. It does not speak the v2 wire. It serves one client at a
time and keeps accepting: a failed handshake, a second client, or a disconnect
closes that connection and returns to `accept()`, so a reconnect does not
restart the hub.

The default `--v4` host is Plan 2B1: it mirrors `nescope`'s window catalog and
captures each subscribed window's committed DMA-BUF.

```bash
cargo run --bin neshub -- --v4 --relay none --window-ipc "$XDG_RUNTIME_DIR/nestri-window.sock"
```

| flag | default | meaning |
| --- | --- | --- |
| `--window-ipc` | `$XDG_RUNTIME_DIR/nestri-window.sock` (`/tmp` fallback) | where nescope dials in to publish its catalog and export buffers |
| `--max-encoders` | 8 | pixelforge encoders the process may hold at once; `0` is refused |
| `--max-bitrate` (`--max-bitrate-kbps`) | 4000 | the stream peak; a profile above it is refused at create, `0` is refused |
| `--layer-capture` | off | serve the Plan 2A synthetic layer window instead of the compositor catalog |

What the 2B1 host does, per event:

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

See [docs/v4-plan2b1.md](../../docs/v4-plan2b1.md) and the runbook and recorded
numbers in
[docs/v4-plan2b1-acceptance.md](../../docs/v4-plan2b1-acceptance.md).
