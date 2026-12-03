# v4 core design — for team review

**Superseded for scope and wire design by `2026-12-03-v4-streaming-core-design.md`.** This document remains the record of the Phase 0 baseline and the client import.

**Status: draft for approval. No product code written.** Work tree: `/mnt/INSTANCES/DEV/nestri/v4-core`, branch `v4-core`, cut from the v2 state `7670988` (2026-10-09). This supersedes the earlier draft `2026-11-26-v4-core-design.md`.

## Intent and why

Build the streaming core v4 will sit on: capture, wire, transport, audio, decode/present. v2 worked and is the baseline; v3 contains improvements worth taking, but v3 is not the base. No control plane, no fleet management, no TUI, no accounts. The design is visible before code lands.

## Owner decisions (fixed)

1. **Location and license:** `nestri`, Apache-2.0. The `nescore` streaming-client code may be moved into `nestri` under Apache-2.0 (owner, 2026-12-02); the client was never meant to be locked down. Import from the v2 checkout `98e0d4d`, not from `dev`. The host agent, edge proxy and control plane stay out of v4.
2. **Compatibility:** none. v4 does not interoperate with v2 or v3; old wires are read for ideas only.
3. **Capture:** hybrid — compositor window buffers without compositor rendering, plus the in-game Vulkan implicit layer for fully-Vulkan windows. Games first; launchers and pop-ups through the compositor path.
4. **Rate control:** measured feedback, samples and real data only. No time-based ratchet, no floating heuristics, no guessing.
5. **Keyframes:** datagrams with dynamic FEC. No reliable streams for keyframes. FEC is zero when there is no loss and rises with measured loss.
6. **Audio:** Opus in-band FEC. Never send the same packet twice. Audio is never synced to video; each path is played on its own.
7. **Envelope:** 720p to 4K, 60 to 120 FPS, any mix. v2 handled the range; v4 must too.
8. **Scope:** streaming core only.
9. **Fan-out:** keep v2's N-client broadcast. One encoder, one bitrate; the hub answers the client having the worst time.
10. **PyroWave:** dormant in the v4 core. The crate may stay in the tree; the core path does not use it.
11. **Process:** no design lands silently; ask the owner on unclear or difficult choices.

## Goals

- One game window streamed end-to-end at 1920x1080@60 on a LAN, with audio and input: first on the v2 stack as a baseline, then on the v4 wire.
- A latency number taken from measurement, split by stage (capture, encode, transport, decode, present), with its clock-offset error bound stated.
- A clean Apache-2.0 tree that builds quickly and contains no business logic.
- Keep the v2 client's measured behaviour while moving it into `nestri` and onto the v4 wire.
- A wire and feedback loop that can grow to 4K/120, dynamic FEC, N clients and hybrid capture without re-architecting.

## Non-goals

- Accounts, billing, fleet rooms, host agents, VM orchestration, TUI, installer.
- Web or mobile clients.
- Multi-window streaming before Phase 3. One window at a time until the core is measured.
- PyroWave in the core path.
- HDR/colour management beyond what v2 already carries; it comes with the 4K phase.
- Compatibility shims of any kind.

## Anti-goals

- Adding buffer depth to hide a fault that should be measured.
- A timer that changes rate, quality or FEC without new evidence.
- Duplicate packets or reliable media streams as a safety blanket.
- Rendering the compositor's atlas just to capture it.
- A latency claim that pretends two clocks are one, or a baseline that hides shared-GPU contention.

## Constraints

- **License:** `nestri` is Apache-2.0. Imported client code is relicensed under it; third-party dependencies keep their own licenses and must be audited at import.
- **Hardware:** host and client both run on `nestripc-1` for now — RX 9060 XT / RADV, live Hyprland session. Encode and decode share one GPU; stage numbers are contaminated by that and must be labelled.
- **No production:** breaks are allowed at any time. Nothing has to stay compatible.
- **Reference workload:** a DRM-free GOG copy of Control Resonant at `/mnt/GAMES/CONTROLResonant/`, 1920x1080 at 60 fps for the first baseline. 720p/1440p/4K and 120 fps are envelope tests later.
- **v2 baseline:** the host components at `7670988` build green (`cargo check --workspace`, exit 0, 2 warnings, 18 s in a clean archive). The v2 client at `98e0d4d` builds green in `nescore`.

## Branch and tree

- `v4-core` is cut from `7670988`, the protocol revision the v2 client pins. It contains nine Rust members and no client: `nesprotocol`, `nespyro`, `nescapture`, `nescope`, `nesgamepad`, `neshub`, `nesinit`, `neswire`, `nesdoctor`.
- `v4-refresh` points at `dev` HEAD (`c02cef7`), 165 commits ahead of v2. It is left untouched. After approval, either retire it or reset it to `v4-core`'s tip; `dev` keeps the old commits.
- First commit on `v4-core`: remove `apps/api`, `apps/auth`, `packages/`, the TS workspace files, and docker/deploy docs that only serve them. Keep `docs/media-transport.md`. Keep `nesdoctor`, `nesgamepad` and `nesinit`: `nesinit` carries the ticket in the VM shape and `nesgamepad` is the controller path.
- Import commit: copy `crates/nesclient`, `crates/nesrecon`, `crates/nesmedia`, `crates/nespaint`, `crates/neslan` and `apps/nesvideo` from `nescore` at `98e0d4d` into `nestri`, switch their `nesprotocol`/`nespyro` dependencies to workspace paths, and record the source revision in `docs/imports.md`. History stays in `nescore`; the import commit is the provenance.

## Approaches considered

| Approach | What it means | Trade-off | Verdict |
|---|---|---|---|
| A. Reproduce v2, then move the client in and replace the wire | Run v2 locally; import the v2 client into `nestri`; adapt it to the v4 wire; then rate/FEC and capture | Fastest route to a real picture and a real number; reuses measured v2 behaviour; risk of carrying v2 assumptions if changes are not deliberate | **Chosen** |
| B. Design the v4 wire first, rewrite the client fresh | Clean assumptions from day one; no v2 code | Months before a picture; throws away the decode/playout work v2 already measured; harder to attribute latency | Rejected |
| C. New standalone folder / orphan branch | Maximum clean-slate feel | Loses history and license continuity; a second tree to sync; v2 host code still has to be copied in | Rejected |

Route A is not "keep v2". It is "get a working benchmark, then earn every change with a measurement."

## Phase 0 — reproduce the v2 stack locally

Processes on the host, all from `v4-core` at the v2 rev:

```
game (Vulkan)
  └─ nescapture implicit layer  →  /tmp/nestri-video.sock  →  neshub
PipeWire sink
  └─ neswire (Opus, 5 ms)       →  /tmp/nestri-audio.sock  →  neshub
nescope (headless Wayland compositor)
  ←  /tmp/nestri-input.sock     ←  neshub
  →  stats/cursor IPC           →  neshub
neshub (iroh endpoint, ticket in its log, 4 ALPNs)
```

Client for this phase: the v2 `nesvideo` binary built from `nescore` at `98e0d4d`, before the import. It is the reference harness and the source of the code that will move in Phase 1.

### Phase 0 acceptance

1. `cargo build --release -p nescope -p neshub -p neswire -p nescapture` succeeds on `nestripc-1`.
2. The layer manifest is installed user-locally and activates only for the game process (`NESCAPTURE_ENABLE=1`).
3. `neshub --relay none` logs a ticket; `nesvideo --ticket <ticket>` connects.
4. Control Resonant runs at 1920x1080@60 under `nescope`, with picture, audio and keyboard/mouse input working.
5. A 60-second session record exists with per-second rows: capture fps, encode ms, dropped frames, video goodput, released/incomplete/never_arrived, audio ms/s, RTT, decode hold, render work p50/p95, present interval p50/p95.
6. The baseline report states the measured stages, marks the host↔client network leg and glass-to-glass as **not yet measurable from one clock**, and states that encode and decode shared one GPU. Phase 1 fixes the clock; a second machine is needed before the stage numbers are clean.

**Result (2026-12-02):** Control Resonant streamed end-to-end at 1920x1080@60, in gameplay, on the v2 stack. Baseline in `docs/phase0/baseline.md`: 60.0 fps, encode 2.95 ms p50, client render interval 17.5 ms p95, audio 999.9 ms/s, no drops. Encode and decode shared the GPU; glass-to-glass was not measured.

### Phase 0 runbook (to be verified, not assumed)

- Build host from `v4-core`; build client from `/mnt/INSTANCES/DEV/nescore/nescore` at `98e0d4d`.
- Start `neshub --relay none`, read the ticket from its log.
- Start `neswire` with the PipeWire sink Control Resonant writes to; verify the sink name on this host.
- Start `nescope --width 1920 --height 1080 --fps 60 -- <game command>` with `NESCAPTURE_ENABLE=1`, `NESCAPTURE_CODEC=h264`, `NESCAPTURE_BITRATE=<measured ceiling>`.
- Confirm the game's Vulkan device hosts the encoder; if the layer falls back to a private device with CPU readback, record it and treat the run as a fallback baseline.
- Start the client; verify all four ALPNs connect, not just video.

Known risks to probe first:

- `nescope` opens libinput directly. Beside a live Hyprland session it may fight for the seat or duplicate input. If it cannot coexist, run it on a separate VT/VM or add a null-input mode before declaring Phase 0 blocked.
- Vulkan Video H.264 encode on RADV may be unavailable or slower than the v2 numbers. Probe before trusting the baseline.
- PipeWire sink naming and `neswire` capture must be verified on this host; v2 docs assume the VM image.
- The v2 client may need system libraries (Vulkan, cpal, winit) not present in the dev environment.
- Shared GPU: encode and decode contend. Label the baseline; do not present its stage split as an unconstrained measurement.

## Phase 1 — import the client and move to the v4 wire

Two sub-steps, both in one phase:

**1a — import and build.** Copy the client-side crates from `nescore` at `98e0d4d`: `nesclient`, `nesrecon`, `nesmedia`, `nespaint`, `neslan`, and `apps/nesvideo`. Switch `nesprotocol` and `nespyro` to workspace paths. Add the workspace dependencies the client needs (`ash`, `ash-window`, `raw-window-handle`, `winit`, `gilrs`, `bytemuck`, `png`, `cosmic-text`, `pollster`, `base64`, `uuid`, `iroh`, `mdns-sd`, `cpal`, `opus-decoder`, `pixelforge`, `cros-codecs`). Rename the app to `nesview` when the binary is touched; the crate can keep its name until then. Acceptance: `cargo check --workspace` green and a v2-wire session runs from the imported client.

**1b — v4 wire.** Both ends move together:

- **Wire crate** (name to be chosen; `nesprotocol` stays at the v2 layout until the swap). Little-endian, since host and client are x86 and v3's big-endian buys nothing here.
- **Frame header:** `u32 frame seq`, `u8 stream id`, `u8 flags`, `u16 header len`, `u64 capture_us`, `u64 sent_us`, plus codec/depth/chroma and canvas/source rects when windowing arrives. Exact bit layout and test vectors are a builder task.
- **Clock:** a four-timestamp probe on the reliable control stream, as v3 does: request, answer (echo + host receive/send), complete (echo + client receive). It yields an offset estimate and an error bound of about half the RTT. `capture_us`/`sent_us` are host-clock values; the client converts with that estimate and reports the bound beside every latency number. Acceptance: the bound is reported and is under 2 ms on the LAN.
- **Client adaptation:** `nesclient` keeps its reassembly, audio playout, input and receiver report, but reads v4 frames. Audio playout keeps v2's device-period + measured-jitter depth, one-step trim and Opus concealment. `nesrecon` keeps its decode and present paths; the frame source changes. No rewrite of the decode backends.
- **N clients:** `neshub` keeps v2's `SessionManager` fan-out. One encoder, one target bitrate; the controller uses the worst report among connected clients. Keyframe requests from any client produce one IDR for all. FEC in Phase 2 is sized from the worst client's loss and sent to every client, since parity is computed once per frame; the cost to a clean client is measured and recorded.
- **Host:** `neshub` writes v4 frames; `nescapture`, `nescope` and `neswire` keep their IPC shapes. Input, control and stats stay on reliable streams.
- **Relay:** iroh relay support stays available (`--relay` as in v2). Test direct first, then a forced relay.

Acceptance for 1b: `nesview` produces picture, audio and input on the v4 wire; stage timings and the clock bound are recorded; decode+present p95 and present interval p95 are no worse than the 1a v2-wire run by more than 2 ms, on the same hardware and with shared-GPU contention stated. Two clients connect at once and both receive a decodable stream.

## Phase 2 — dynamic FEC and rate control

- Keyframe datagrams carry `K` data packets and `R` repair packets. `R=0` when measured loss is zero. The loss-to-redundancy mapping is a builder task, but it is a function of measured loss and queue, never a timer. Cap `R` so repair cannot push the path into the congestion it is protecting. With N clients, `R` is sized from the worst client's loss and the same parity is sent to all; the extra cost to clean clients is recorded.
- Receiver report every second per client on the control stream: goodput, released, incomplete, never_arrived, RTT, selected path. Keyframe requests and encode settings on the same reliable stream.
- Rate inputs: the worst client's receiver report, the worst `backlog_ms` from `datagram_send_buffer_space()`, encoder stage times, selected path `cwnd`/`rtt`. One decision per report, each change attributed to the measurement that caused it. No periodic timer changes the rate by itself. The v2 dispersion estimator's one-sided outlier gets an explicit rule.
- **Impairment rig is a prerequisite:** a network namespace with a veth pair and `tc netem` profiles (0%, 1%, 3% loss; 10/30/60 ms RTT; reordering), so loss and queue behaviour are exercised without a second site. FEC and rate control are not accepted on a clean LAN, where `R` stays zero and the controller never moves.

Acceptance: under each netem profile, each client's loss and backlog match the profile; FEC turns on/off with the worst measured loss; the controller settles without a timer and every change cites a report; no duplicate packets are sent; two clients, one clean and one impaired, both stay decodable.

## Phase 3 — hybrid capture

- Compositor producer: hand the client a window's existing buffer; no atlas render pass.
- In-game producer: keep the implicit layer, selected per window rather than per process where possible.
- Vulkan-only detection: owner has not decided; provisional is explicit opt-in from the launcher, compositor path as default. Ask before building auto-detection.
- Multi-window streams and per-window input identity arrive here.

## Phase 4 — envelope

- 4K and 120 fps runs with the same measurement harness; 720p and 1440p as scaling checks.
- HDR/colour path from v2 (`SurfaceColor`, bitstream VUI) where it still applies.
- Audio in-band FEC enabled; verify consecutive-loss behaviour, since in-band FEC needs the following packet.

## What is deliberately left to the builder

- Exact v4 frame/FEC bit layout and test vectors.
- Name and crate boundaries of the v4 wire crate.
- Which imported modules survive the wire swap and which are deleted.
- The `nescope`-beside-Hyprland probe and the fallback if it fails.
- Task breakdown and tests; none written yet.

## Calls made in this revision (check these while reading)

- **The client is imported, not rewritten.** Owner lifted the block on the client; `nesclient`, `nesrecon`, `nesmedia`, `nespaint`, `neslan` and `nesvideo` move in from `98e0d4d` under Apache-2.0.
- **Phase 0 still uses the v2 client before the import.** It is the only thing that speaks the v2 wire and it is the same code that moves in Phase 1.
- **Public client speaks v4 from the start.** v2's reliable-keyframe receive path is not implemented in a new client; the imported code already has it for Phase 0/1a, and the v4 wire removes it in 1b.
- **No `sent_us` added to the v2 payload.** The v2 frame body has no length field; inserting shifts every parser offset and appending feeds the decoder. Phase 0 reports stages only; Phase 1's wire carries timestamps natively.
- **Clock probe is part of Phase 1.** Without it, no glass-to-glass number exists.
- **Impairment rig is part of Phase 2.** A clean LAN cannot validate FEC or rate control.
- **Relay support is kept.** It is configuration, not architecture.
- **N-client fan-out is kept**, with one encoder and worst-client decisions. Per-client repair generation is rejected: parity is computed once per frame.
- **PyroWave is dormant**, so the v4 wire does not carry its metadata and the core client does not need its compute decode path.
- **Branch:** keep `v4-core`; retire or reset `v4-refresh` after approval.

## Open questions for the owner

1. **Vulkan-only detection:** explicit opt-in from the launcher, or automatic detection? This is Phase 3, but the answer changes what metadata the compositor and launcher must carry.
2. **Import scope:** this design imports the client-side crates only. The rest of `nescore` (host agent, edge, control plane) stays out. Confirm that is the intended boundary.

## Approval

Nothing is built until this document is approved. After approval: write the task plan, then implement Phase 0.
