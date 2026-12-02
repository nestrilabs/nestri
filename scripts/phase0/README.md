# Phase 0 — v2 baseline reproduction

Phase 0 runs the v2 host pipeline on `nestripc-1` and connects the v2 client to it. Nothing here is v4 product code; the output is a measured baseline, a runbook and scripts.

## Order

1. `probe.sh` — capability probe. A missing required line stops the phase.
2. `build-host.sh` — release build of `nescope`, `neshub`, `neswire`, `nescapture`.
3. `install-layer.sh` — user-local Vulkan implicit-layer manifest.
4. `start-hub.sh` — `neshub` with relays off, ticket and IPC sockets.
5. `start-game.sh` — Control Resonant under `nescope` with Proton-Wayland.
6. `build-client.sh` — the v2 `nesvideo` from `nescore` at `98e0d4d`.
7. `run-session.sh` — one end-to-end session.
8. `measure.sh` — 60-second record and the baseline table.

## Ground rules

- Host and client share one GPU. Every number is labelled with that contention.
- Glass-to-glass is not measurable in Phase 0: the host and client have no shared clock. The report says so instead of inventing a number.
- The layer is implicit and loads into every Vulkan process. `NESCAPTURE_ENABLE=1` activates it; keep it out of unrelated processes.
- If `nescope` fights the live Hyprland seat, stop and record it in `docs/phase0/blockers.md`. Do not run the rest of the phase on a broken desktop.
