# Nestri v4 streaming core

The realtime half of Nestri: capture a game's Vulkan frames, encode them on the GPU that drew them, carry video, audio and input over QUIC, and put the picture back on a client's screen with as little latency as the path allows.

This tree is the v4 core. It contains no accounts, billing, fleet management, control plane or host installer. Those are not part of this repository's scope.

## What is here

| | |
|---|---|
| `apps/nescope` | Headless Wayland compositor for one fullscreen game. Hosts the client window and carries input. |
| `apps/nescapture` | Vulkan implicit layer. Captures at `vkQueuePresentKHR` and encodes with Vulkan Video on the game's own device. |
| `apps/neshub` | The iroh endpoint. Serves the ticket, fans encoded media out to clients, carries input back. |
| `apps/neswire` | PipeWire audio capture to Opus, 5 ms packets. |
| `apps/nesgamepad` | Controller input from the host side. |
| `apps/nesinit` | Guest init and ticket handoff. |
| `apps/nesdoctor` | Host capability probe. |
| `crates/nesprotocol` | The v2 wire. Replaced by the v4 wire in Phase 1. |
| `crates/nespyro` | PyroWave, the LAN codec. Dormant in the v4 core path. |

## Build

```sh
cargo build --release
```

Linux only for the capture and compositor paths. Vulkan Video encode and decode are required for the intended pipeline; the capability probe reports what the machine actually offers.

## Status

Phase 0 reproduces the v2 stack on one machine to establish a measured baseline. The design is in `docs/superpowers/specs/2026-12-02-v4-core-design.md`; the Phase 0 plan and runbook are in `docs/superpowers/plans/` and `docs/phase0/`.

## License

Apache-2.0. See `LICENSE`.
