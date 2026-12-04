# nescope

A lightweight headless Wayland compositor designed for game capture scenarios. nescope creates a complete compositor environment for games while delegating frame capture to an external Vulkan interception layer.

## Overview

nescope is built on top of [Smithay](https://smithay.org/), the Rust Wayland compositor framework. Unlike traditional compositors that manage window rendering and buffer scanout, nescope operates in **headless mode**—it provides the Wayland/X11 environment games expect but never allocates GBM buffers or performs rendering.

```
┌─────────────────┐
│   nescope       │  ← Headless Wayland compositor
├─────────────────┤
│ Virtual Output  │  ← 1920x1080 @ 60Hz (configurable)
│ XWayland        │  ← X11 compatibility layer
│ DMA-BUF (v4)    │  ← Required for XWayland DRI3
│ wp_color_mgmt   │  ← HDR signaling
│ gamescope WSI   │  ← Vulkan bypass protocol
└────────┬────────┘
         │
         ▼
┌─────────────────┐
│   Game          │  ← Render target
└────────┬────────┘
         │ frame capture
         ▼
┌─────────────────┐
│   nescapture    │  ← Vulkan layer, inside the game's own process
└─────────────────┘
```

## Architecture

### Core Components

| Module               | Purpose                                                                          |
| -------------------- | -------------------------------------------------------------------------------- |
| `main.rs`            | CLI entry point, event loop, process management                                  |
| `state.rs`           | `NescopeState` — central compositor state, Wayland globals                       |
| `handlers.rs`        | Smithay protocol handlers (`CompositorHandler`, `XdgShellHandler`)               |
| `xwm.rs`             | X11 window management                                                            |
| `focus.rs`           | Keyboard focus routing for X11 windows                                           |
| `input.rs`           | Input decoding and injection via `calloop::channel`                              |
| `input_ipc.rs`       | The client side of `neshub`'s input socket                                       |
| `libinput_backend.rs`| Real input devices, when there are any                                           |
| `hdr.rs`             | HDR / colour management protocol handlers                                        |
| `gpu_readback.rs`    | Reading a dmabuf back to the CPU, for screenshots                                |
| `screenshot_ipc.rs`  | Serving captures to whoever is listening                                         |
| `screenshot_wire.rs` | The screenshot frame format                                                      |
| `protocols/`         | Generated gamescope swapchain bindings                                           |
| `bin/nescope-shot.rs`| Ask a running nescope what is on screen                                          |

### Design Decisions

1. **Headless Operation**: nescope never allocates GBM buffers. The DMA-BUF global exists solely so XWayland can initialize DRI3/GBM/glamor.

2. **Frame Callbacks**: Driven by an internal calloop timer at the configured FPS, not by a real scanout. This keeps the game's render loop alive.

3. **Input via Channel**: Input events arrive through a `calloop::channel::Sender<InputEvent>` rather than being decoded from a proxy connection. This allows external code (streaming servers, test harnesses) to inject input.

4. **Process Subreaper**: nescope registers as a subreaper (`PR_SET_CHILD_SUBREAPER`) so orphaned descendants — a launcher that execs the real client and exits, say — are reparented to it rather than to PID 1, and can be cleaned up reliably.

5. **Two shapes, one binary**: given a command after `--`, nescope launches it and exits when it and its windows are gone. Given none, it comes up as a plain compositor and waits for something to connect. The second is what a real session needs, where the processes that draw are started by something else entirely.

## Building

```sh
cargo build --release
```

## Usage

```text
nescope [OPTIONS] [-- <command> [args...]]

Options:
  --width  <N>             Output width  [default: 1920]
  --height <N>             Output height [default: 1080]
  --fps    <N>             Virtual refresh rate [default: 60]
  --hdr                    Enable HDR protocols
  --socket <NAME>          Wayland socket name [default: nescope-0]
  --input-ipc <PATH>       neshub's input socket [default: /tmp/nestri-input.sock]
  --window-ipc <PATH>      neshub's window catalog socket [default: $XDG_RUNTIME_DIR/nestri-window.sock, /tmp fallback]
  --screenshot-ipc <PATH>  Serve screenshots here [default: off]
  --render-device <PATH>   GPU to pin the workload to, e.g. /dev/dri/renderD128
  --x-display <N>          XWayland display number [default: 1]
```

The command is optional; see design decision 5 above.

### Environment Variables

| Variable         | Effect                                 |
| ---------------- | -------------------------------------- |
| `DISPLAY`        | XWayland display (`:N`)                |
| `NESCOPE_WIDTH`  | Override `--width`                     |
| `NESCOPE_HEIGHT` | Override `--height`                    |
| `NESCOPE_FPS`    | Override `--fps`                       |
| `NESCOPE_HDR`    | Enable HDR                             |
| `NESCOPE_SOCKET` | Override socket name                   |
| `NESCOPE_INPUT_IPC` | Override `--input-ipc`              |
| `NESCOPE_WINDOW_IPC` | Override `--window-ipc`             |
| `NESCOPE_SCREENSHOT_IPC` | Override `--screenshot-ipc`  |
| `NESCOPE_RENDER_DEVICE` | Override `--render-device`    |
| `NESCOPE_X_DISPLAY` | Override `--x-display`              |
| `RUST_LOG`       | Tracing filter (e.g., `nescope=debug`) |

### Example

```sh
# Wrap one program at 1440p with HDR
nescope --width 2560 --height 1440 --hdr -- %command%

# Plain compositor mode: come up and wait for clients
nescope --x-display 1

# Debug logging
RUST_LOG=nescope=debug nescope -- %command%
```

### Seeing what is on screen

nescope is headless, so a black stream, a window that never mapped and a client
rendering fine all look identical from outside. `nescope-shot` is the listener
side of the screenshot socket:

```sh
# start this first — nescope dials out
nescope-shot --socket /tmp/nestri-screenshot.sock --watch --out shot.ppm
nescope --screenshot-ipc /tmp/nestri-screenshot.sock -- <program>
```

## Window catalog and compositor buffers (v4 Plan 2B1)

nescope can publish what it is showing to `neshub` over a Unix
`SOCK_SEQPACKET` socket (`--window-ipc`, default `$XDG_RUNTIME_DIR/nestri-window.sock`; `/tmp/nestri-window.sock` only when the runtime directory is unset).
nescope dials the hub; a hub that is not listening logs one warning and turns
catalog publishing off without affecting the compositor.

What goes over the socket:

- one stable, never-reused `WindowId` per mapped toplevel, plus title, app id,
  role, logical size, focus, fullscreen, primary hint and `sources`;
- `sources` is a bit set. `0x01` (`COMPOSITOR`) is set only when the window's
  committed buffer is a DMA-BUF with an exportable read fence; a `wl_shm`
  window, a window with no buffer, or a buffer whose fence cannot be exported
  loses it. `0x02` (`LAYER`) is set when a capture layer in the client's
  process names the window's surface and has announced the picture its encoder
  produces. `0x03` advertises both; neshub prefers the compositor while it is
  complete. `0x00` means neither producer exists and a subscription is refused;
- a `BufferFrame` — plane geometry plus one fd per plane and a mandatory
  sync-file fd — only for a window the hub has requested with
  `BufferRequest`.

nescope holds the renderer `Buffer` that produced an exported frame until the
hub's matching `BufferAck`, so the client can never be told to reuse pixels an
encoder is still reading. `BufferCancel` (the last subscriber left) drops the
request and any hold. A hub disconnect cancels every outstanding request, so a
dead hub cannot leave the compositor holding buffers.

`wl_shm` clients are catalogued and visible in `nesvideo --list-windows` but
cannot be streamed by Plan 2B1: the plan's only source is the compositor's
committed DMA-BUF, and converting an shm buffer would be the CPU copy it
forbids.

## Layer surface registry (v4 Plan 2B2)

A window the compositor cannot supply — an X11 window unmapped by a minimize or
fullscreen transition, an exclusive-fullscreen client, eventually a client whose
committed buffer is not a DMA-BUF — can still be captured by the `nescapture`
layer inside its process. nescope listens on a dedicated registry so the layer
can say which surface is which:

| | |
| --- | --- |
| path | `$XDG_RUNTIME_DIR/nestri-layer.sock`, falling back to `/tmp/nestri-layer.sock` only when `XDG_RUNTIME_DIR` is unset |
| transport | Unix `SOCK_SEQPACKET`, one message per datagram |
| mode | `0600`; `SO_PASSCRED`; every message must carry `SCM_CREDENTIALS` |
| messages | `Added(surface)`, `Removed(surface)`, `Format(surface, picture)` |

The registry has no CLI flag: the same path function is used by nescope and
nescapture, so the two cannot disagree. nescope binds it before a workload is
launched. A missing socket disables layer attribution with one warning and
leaves the compositor untouched.

The pid on a message is the kernel's `SCM_CREDENTIALS`; a message without one,
or from another uid, is dropped and never attributed. The key is the native
surface name — `(wayland protocol id)` with the sender pid, or an X11 window id.
nescope maps it to the catalogued `WindowId` by the window's surface tree; a key
that arrives before its window opens is kept pending and consumed when the
window is published. `Added` alone does not make a source: only `Format` says
which codec, size, rate, bit depth and chroma the encoder behind that surface
produces, and only then is `LAYER` advertised and a `LayerStream { window, pid,
format }` sent to the hub. A repeated `Added`/`Format` after a remap or encoder
re-init is idempotent; a `Removed`, a destroyed surface, or a peer going away
retracts the bit and publishes `Changed` if the record actually moved.

The same composition rule is used by every writer:

```
COMPOSITOR  when the committed buffer is a usable DMA-BUF
LAYER       when a layer names the window and its encoder announced a picture
both        advertised together; neshub selects COMPOSITOR
neither     not streamable; a subscribe is refused with CAPTURE_UNAVAILABLE
```

A window with a mapped popup or subsurface keeps `COMPOSITOR` and does not
advertise `LAYER`: the layer captures only the main swapchain, so its picture
would omit the overlay. An unmapped X11 window keeps its catalog entry and id,
loses `COMPOSITOR`, and keeps `LAYER` while the swapchain exists — that is the
source-switch trigger recorded in the acceptance run.

When the selected source changes, nescope publishes `Changed` with the new
`sources`; the record's width and height are the window's geometry. The hub
substitutes the registered layer `CaptureFormat` before broadcasting when the
selection moves to the layer, so the client re-subscribes at the picture the
layer actually produces rather than the retired compositor's buffer size. nescope
receives one `BufferCancel` and one `BufferRequest` from the hub; on the request
it re-sends a possibly lost `LayerStream` binding, which is why a `LAYER`-only
window still receives the request it cannot answer with a compositor buffer.
The hub retires the old session and starts the new one on a keyframe.

See [`docs/v4-plan2b2.md`](../../docs/v4-plan2b2.md) and
[`docs/v4-plan2b2-acceptance.md`](../../docs/v4-plan2b2-acceptance.md).

See [`docs/v4-plan2b1.md`](../../docs/v4-plan2b1.md) and
[`docs/v4-plan2b1-acceptance.md`](../../docs/v4-plan2b1-acceptance.md).

## Input injection (v4 Plan 3B)

nescope dials neshub's input socket (`--input-ipc`) and reads one frame per
message. A v4 frame is `[version u8 = 1][window u32 LE][kind u8][payload]`; an
older frame with no target keeps its seat-wide meaning. A targeted frame first
resolves the catalog id against the mapped windows and focuses that window;
input for a vanished id is dropped rather than injected into whatever happens
to hold focus. A viewer's event never arrives here: neshub refuses it before
the input IPC.

- A key carries an `InputMode`. `logical` is an XKB keysym, which nescope
  resolves against the host keymap (pressing the modifier level that produces
  it); `physical` is a USB HID usage, which nescope translates straight to an
  evdev keycode, so the host layout cannot change which key moves.
- A key that commits text is a text tap in either mode: the press injects the
  text's keysyms, the release has nothing left to release and is ignored.
- A targeted pointer is normalized to millionths of the window; motion, button
  and scroll are applied to the window's surface without moving the host
  pointer outside it.
- Pointer presence (`CursorPresence`) is not injected. It is broadcast by the
  hub to the other viewers of the window and drawn by the client.

See [docs/v4-plan3b-acceptance.md](../../docs/v4-plan3b-acceptance.md).

## HDR Support

nescope supports two HDR signaling paths:

1. **wp_color_management_v1** — Standard Wayland staging protocol used by Wine/Proton/SDL2 when requesting HDR via Vulkan color-space extensions (disabled by default).

2. **gamescope_swapchain_factory_v2** — Valve's private protocol used by the gamescope WSI Vulkan layer. This is the primary path for Steam games using `PROTON_ENABLE_NVAPI`.

When `--hdr` is enabled, nescope:

- Advertises both protocol globals
- Sets `ENABLE_GAMESCOPE_WSI=1` and `GAMESCOPE_WAYLAND_DISPLAY=$(socket_path_here)` on the X11 root window
- Tracks per-surface color space for external capture layer retrieval

## Shutdown Behavior

- **First SIGINT/SIGTERM**: Sets an atomic flag; the event loop exits cleanly, killing all child process groups.
- **Second signal**: Falls through to OS default handler (hard kill).

nescope waits 5 seconds after the last mapped window disappears before exiting, allowing save-game/cleanup processes to complete.

## Dependencies

- **smithay** — Wayland compositor framework (`wayland_frontend`, `xwayland`, `backend_drm`, `desktop`, `renderer_pixman`)
- **wayland-client** — Connects to host compositor (if needed)
- **calloop** — Event loop
- **tracing** — Structured logging
- **clap** — CLI parsing
- **x11rb** — X11 atom management

## What nescope does not do

Frames reach the client through [`nescapture`](../nescapture), which captures
inside the workload's process, and [`neshub`](../neshub), which muxes and
sends. In v4 Plan 2B1 the other path is nescope's own window IPC: the hub asks
for a catalogued window and nescope exports that window's committed DMA-BUF
without rendering or copying it. Input arrives the same way in reverse.
nescope provides the display those components need and injects what they hand
it; it never touches the network.

## Licence

Apache 2.0. See [LICENSE](../../LICENSE).
