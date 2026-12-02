# v4 core design — for team review

**Status: draft for approval. No product code written.** Work tree: `/mnt/INSTANCES/DEV/nestri/v4-core`, branch `v4-core`, cut from the v2 state `7670988` (2026-10-09). This supersedes the earlier draft `2026-11-26-v4-core-design.md`, which was written from the post-v2 tree and left questions open that are now answered.

## Intent and why

Build the streaming core v4 will sit on: capture, wire, transport, audio, decode/present. v2 worked and is the baseline to reproduce; v3 contains improvements worth taking, but v3 is not the base. No control plane, no fleet management, no TUI, no accounts. The design is visible before code lands.

## Owner decisions (fixed)

1. **Location:** `nestri`, Apache-2.0. `nescore` is private and UNLICENSED; its code is not ported. v3-derived code may be carried into `nestri` (owner, 2026-11-26).
2. **Compatibility:** none. v4 does not interoperate with v2 or v3; old wires are read for ideas only.
3. **Capture:** hybrid — compositor window buffers without compositor rendering, plus the in-game Vulkan implicit layer for fully-Vulkan windows. Games first; launchers and pop-ups through the compositor path.
4. **Rate control:** measured feedback, samples and real data only. No time-based ratchet, no floating heuristics, no guessing.
5. **Keyframes:** datagrams with dynamic FEC. No reliable streams for keyframes. FEC is zero when there is no loss and rises with measured loss.
6. **Audio:** Opus in-band FEC. Never send the same packet twice. Audio is never synced to video; each path is played on its own.
7. **Envelope:** 720p to 4K, 60 to 120 FPS, any mix. v2 handled the range; v4 must too.
8. **Scope:** streaming core only.
9. **Process:** no design lands silently; ask the owner on unclear or difficult choices.

## Goals

- One game window streamed end-to-end at 1920x1080@60 on a LAN, with audio and input: first on the v2 stack as a baseline, then on the v4 wire with a public client.
- A latency number taken from measurement, split by stage (capture, encode, transport, decode, present), with its clock-offset error bound stated.
- A clean Apache-2.0 tree that builds quickly and contains no business logic.
- A public client that replaces the private v2 client without losing its measured behaviour.
- A wire and feedback loop that can grow to 4K/120, dynamic FEC and hybrid capture without re-architecting.

## Non-goals

- Accounts, billing, fleet rooms, host agents, VM orchestration, TUI, installer.
- Web or mobile clients.
- Multi-window streaming before Phase 3. One window at a time until the core is measured.
- HDR/colour management beyond what v2 already carries; it comes with the 4K phase.
- Compatibility shims of any kind.
- PyroWave in the core path (owner question; provisional: dormant).

## Anti-goals

- Adding buffer depth to hide a fault that should be measured.
- A timer that changes rate, quality or FEC without new evidence.
- Duplicate packets or reliable media streams as a safety blanket.
- Rendering the compositor's atlas just to capture it.
- A design that only works because the host and client are on one machine, or a latency claim that pretends two clocks are one.

## Constraints

- **License:** only `nestri` (Apache-2.0) and public dependencies. The v2 client `nesvideo` and `nesrecon` live in `nescore` and cannot be copied in.
- **Hardware:** host is `nestripc-1`, RX 9060 XT / RADV, live Hyprland session. Vulkan Video encode/decode support and timings must be probed, not assumed.
- **No production:** breaks are allowed at any time. Nothing has to stay compatible.
- **Reference workload:** one Vulkan game at 1920x1080 and 60 fps for the first baseline. 720p/1440p/4K and 120 fps are envelope tests later.
- **v2 baseline:** the host components at `7670988` build green (`cargo check --workspace`, exit 0, 2 warnings, 18 s in a clean archive).

## Branch and tree

- `v4-core` is cut from `7670988`, the protocol revision the v2 client pins (`nescore` at `98e0d4d`). It contains nine Rust members and no client: `nesprotocol`, `nespyro`, `nescapture`, `nescope`, `nesgamepad`, `neshub`, `nesinit`, `neswire`, `nesdoctor`.
- `v4-refresh` currently points at `dev` HEAD (`c02cef7`), 165 commits ahead of v2. It is left untouched. Once this design is approved, either retire it or reset it to `v4-core`'s tip; `dev` keeps the old commits.
- First commit on `v4-core`: remove `apps/api`, `apps/auth`, `packages/`, the TS workspace files, and docker/deploy docs that only serve them. Keep `docs/media-transport.md`. Do not delete `nesdoctor`, `nesgamepad` or `nesinit` yet: `nesinit` carries the ticket in the VM shape and `nesgamepad` is the controller path. They are peripheral, not business logic.

## Approaches considered

| Approach | What it means | Trade-off | Verdict |
|---|---|---|---|
| A. Reproduce v2 end-to-end, then replace in measured steps | Run the v2 host and a client locally; establish the baseline; then replace client and wire together, then rate/FEC, then capture | Fastest route to a real picture and a real number; risk of inheriting v2 assumptions if replacements are not deliberate | **Chosen** |
| B. Design the v4 wire first, build thin host/client against it | Clean assumptions from day one; v2 code only as reference | No picture until wire, transport, client and host all exist; more unknowns before the first measurement; harder to attribute latency | Rejected for now |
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

Client for this phase only: the v2 `nesvideo` binary built locally from the `nescore` checkout at `98e0d4d`. It is a black-box harness. No source, crate or file from it enters `v4-core`; it is not linked or redistributed. If the owner prefers not to touch that tree at all, Phase 0 starts with the public client and takes longer.

Why this harness: it is the only client that already speaks the v2 wire, and its overlay reports decode hold, render phases and present timing.

### Phase 0 acceptance

1. `cargo build --release -p nescope -p neshub -p neswire -p nescapture` succeeds on `nestripc-1`.
2. The layer manifest is installed user-locally and activates only for the game process (`NESCAPTURE_ENABLE=1`).
3. `neshub --relay none` logs a ticket; `nesvideo --ticket <ticket>` connects.
4. A Vulkan game runs at 1920x1080@60 under `nescope`, with picture, audio and keyboard/mouse input working.
5. A 60-second session record exists with per-second rows: capture fps, encode ms, dropped frames, video goodput, released/incomplete/never_arrived, audio ms/s, RTT, decode hold, render work p50/p95, present interval p50/p95.
6. The baseline report states the measured stages and explicitly marks the host↔client network leg and glass-to-glass as **not yet measurable from one clock**. If client and host share the GPU, the report says so. Phase 1 fixes this with a clock probe.

### Phase 0 runbook (to be verified, not assumed)

- Build host from `v4-core`; build client from `/mnt/INSTANCES/DEV/nescore/nescore` at `98e0d4d`.
- Start `neshub --relay none`, read the ticket from its log.
- Start `neswire` with the PipeWire sink the game writes to; verify the sink name on this host.
- Start `nescope --width 1920 --height 1080 --fps 60 -- <game>` with `NESCAPTURE_ENABLE=1`, `NESCAPTURE_CODEC=h264`, `NESCAPTURE_BITRATE=<measured ceiling>`.
- Confirm the game's Vulkan device hosts the encoder; if the layer falls back to a private device with CPU readback, record it and treat the run as a fallback baseline.
- Start the client; verify all four ALPNs connect, not just video.

Known risks to probe first:

- `nescope` opens libinput directly. Beside a live Hyprland session it may fight for the seat or duplicate input. If it cannot coexist, run it on a separate VT/VM or add a null-input mode before declaring Phase 0 blocked.
- Vulkan Video H.264 encode on RADV may be unavailable or slower than the v2 numbers. Probe before trusting the baseline.
- PipeWire sink naming and `neswire` capture must be verified on this host; v2 docs assume the VM image.
- The v2 client may need system libraries (Vulkan, cpal, winit) not present in the dev environment.
- If host and client share one GPU, encode and decode contend. This contaminates stage numbers; label the baseline and use a second machine for the numbers that matter.

## Phase 1 — v4 wire and the public client

The public client is **not** built against the v2 wire. Implementing v2's reliable-keyframe receive path (out-of-order release, holding a gap open for an inbound keyframe stream) would be the most intricate part of the client and is deleted by the v4 wire one phase later. Instead, Phase 0's v2 harness stays as the reference, and Phase 1 delivers both ends of the v4 wire:

- **Wire crate** (name to be chosen; `nesprotocol` stays untouched at the v2 layout until then). Little-endian, since host and client are x86 and v3's big-endian buys nothing here.
- **Frame header:** `u32 frame seq`, `u8 stream id`, `u8 flags`, `u16 header len`, `u64 capture_us`, `u64 sent_us`, plus codec/depth/chroma and canvas/source rects when windowing arrives. Exact bit layout and test vectors are a builder task.
- **Clock:** a four-timestamp probe on the reliable control stream, as v3 does: request, answer (echo + host receive/send), complete (echo + client receive). It yields an offset estimate and an error bound of about half the RTT. `capture_us`/`sent_us` are host-clock values; the client converts with that estimate and reports the bound beside every latency number. Acceptance: the bound is reported and is under 2 ms on the LAN.
- **Client:** new `nesclient` (transport, reassembly, audio playout, input, receiver report) and `nesview` (winit, Vulkan present, one decode path). Re-derived from the wire and the measured behaviour in `docs/v2-actual-client-recon.md`; no code copied from `nescore`. Audio playout keeps v2's device-period + measured-jitter depth, one-step trim and Opus concealment. H.264 via Vulkan Video if the probe says yes, VA-API as fallback. No reconstruction passes yet.
- **Host:** `neshub` writes v4 frames; `nescapture`, `nescope` and `neswire` keep their IPC shapes. Input, control and stats stay on reliable streams.
- **Relay:** iroh relay support stays available (`--relay` as in v2). Phase 1 tests direct first, then a forced relay; a LAN-only client is not the goal.

Acceptance: `nesview` produces picture, audio and input on the v4 wire; stage timings and the clock bound are recorded; its decode+present p95 is within 3 ms of the v2 harness and its present interval p95 within 2 ms on the same hardware, with shared-GPU contention noted if applicable. The v2 client stops being required after this phase.

## Phase 2 — dynamic FEC and rate control

- Keyframe datagrams carry `K` data packets and `R` repair packets. `R=0` when measured loss is zero. The loss-to-redundancy mapping is a builder task, but it is a function of measured loss and queue, never a timer. Cap `R` so repair cannot push the path into the congestion it is protecting.
- Receiver report every second on the control stream: goodput, released, incomplete, never_arrived, RTT, selected path. Keyframe requests and encode settings on the same reliable stream.
- Rate inputs: receiver report, `backlog_ms` from `datagram_send_buffer_space()`, encoder stage times, selected path `cwnd`/`rtt`. One decision per report, each change attributed to the measurement that caused it. No periodic timer changes the rate by itself. The v2 dispersion estimator's one-sided outlier gets an explicit rule.
- **Impairment rig is a prerequisite:** a network namespace with a veth pair and `tc netem` profiles (0%, 1%, 3% loss; 10/30/60 ms RTT; reordering), so loss and queue behaviour are exercised without a second site. FEC and rate control are not accepted on a clean LAN, where `R` stays zero and the controller never moves.

Acceptance: under each netem profile, the receiver's loss and backlog match the profile; FEC turns on/off with measured loss; the controller settles without a timer and every change cites a report; no duplicate packets are sent.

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
- Choice of decode backend for `nesview` after a probe on `nestripc-1`.
- How the layer is selected for one window rather than every Vulkan process.
- The `nescope`-beside-Hyprland probe and the fallback if it fails.
- Task breakdown and tests; none written yet.

## Calls made in this revision (check these while reading)

- **Phase 1 and 2 merged in ordering, not in content:** the public client speaks v4 from the start; the v2 client is Phase 0's harness only. This avoids building the reliable-keyframe receive path that v4 deletes.
- **No `sent_us` added to the v2 payload.** The v2 frame body has no length field; inserting shifts every parser offset and appending feeds the decoder. Phase 0 reports stages only; Phase 1's wire carries timestamps natively.
- **Clock probe is part of Phase 1, not deferred.** Without it, no glass-to-glass number exists.
- **Impairment rig is part of Phase 2, not optional.** A clean LAN cannot validate FEC or rate control.
- **Relay support is kept.** It is configuration, not architecture; dropping it silently would make the client LAN-only.
- **Phase 1 parity tolerance:** decode+present p95 within 3 ms and present interval p95 within 2 ms of the v2 harness on the same hardware. Calibrate after the first run; do not tune the target to make a backend pass.
- **Branch:** keep `v4-core`; retire or reset `v4-refresh` after approval.

## Open questions for the owner

1. **Client machine:** is there a second machine for the client in Phase 0–1, or does it run on `nestripc-1` beside the host? Shared GPU means encode and decode contend and stage numbers are contaminated; a second box changes the probe list and the baseline's meaning. If there is one, what GPU/OS?
2. **Fan-out:** is one client per session the v4 invariant, or must the hub keep v2's N-client broadcast? One repair stream and one bitrate cannot satisfy clients with different loss; multi-client reshapes Phase 2's header and controller.
3. **PyroWave:** keep `nespyro` as the LAN codec in v4, or drop it from the core? Keeping it adds a compute-shader decode path and per-frame metadata to Phase 1/2; dropping it removes a crate, a codec id and a transport branch.
4. **Phase 0 harness:** is building the private v2 `nesvideo` locally as a black-box test client acceptable? No code would enter `v4-core`.
5. **First reference game:** which installed Vulkan title should the baseline use? It should have a stable frame rate and no launcher weirdness.

## Approval

Nothing is built until this document is approved. After approval: write the task plan, then implement Phase 0.
