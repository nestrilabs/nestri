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
- `sources = 0x01` (`COMPOSITOR`) only when the window's committed buffer is a
  DMA-BUF with an exportable read fence; a `wl_shm` window, a window with no
  buffer, or a buffer whose fence cannot be exported stays catalogued with
  `sources = 0x00` and is refused by the hub;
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

See [`docs/v4-plan2b1.md`](../../docs/v4-plan2b1.md) and
[`docs/v4-plan2b1-acceptance.md`](../../docs/v4-plan2b1-acceptance.md).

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
