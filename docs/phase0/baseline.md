# Phase 0 baseline — 2026-12-02

The v2 stack running end-to-end on `nestripc-1`, measured from the v2 client's per-second session record.

## Setup

| | |
|---|---|
| Host and client | the same machine, `nestripc-1` |
| GPU | AMD Radeon RX 9060 XT (RADV GFX1200), Mesa 27.0.0-devel |
| Display | Hyprland, 1920x1080 at 120 Hz |
| Game | Control Resonant, `/mnt/GAMES/CONTROLResonant`, launched under `nescope` via Proton-Wineland and `umu-run` |
| Capture | `nescapture` Vulkan implicit layer, on the game's own device |
| Codec | H.264, CBR 8000 kbps, 1920x1080 at 60 fps |
| Transport | iroh over loopback, relays disabled |
| Client decode | Vulkan Video H.264, MAILBOX present |
| Audio | Opus 2ch, 5 ms packets, device period 512 frames (10.7 ms) |

**The game was on its front-end, not in gameplay.** Input was not driven during the recording, so this is a launch-to-stream baseline, not an in-game one. Rerun after the input path is confirmed to get gameplay numbers.

**Encode and decode shared one GPU.** Both numbers are contaminated by that contention. A second machine is required before the stage split is clean.

**The host↔client network leg and glass-to-glass are not measured.** Host and client have no shared clock in this phase; the clock probe arrives with the v4 wire in Phase 1. Do not read the table as end-to-end latency.

## Result

| metric | p50 | p95 | max |
|---|---:|---:|---:|
| `video_frames` (fps) | 60.0 | 60.0 | 61.0 |
| `audio_ms_per_s` | 999.9 | 999.9 | 1005.6 |
| `arrival_p95_ms` | 2.00 | 3.00 | 3.00 |
| `render_work_p95_ms` | 0.07 | 0.09 | 0.10 |
| `render_interval_p95_ms` | 17.4 | 17.7 | 17.8 |
| `render_refresh_ms` | 8.33 | 8.33 | 8.33 |
| `hub_encode_ms` | 3.02 | 3.20 | 3.27 |
| `hub_encode_fps` | 60.0 | 60.0 | 61.0 |

| counter | total over 64 s |
|---|---:|
| `video_dropped` | 0 |
| `video_incomplete` | 0 |
| `video_never_arrived` | 0 |
| `video_skipped` | 0 |
| `audio_concealed` | 0 |
| `audio_dropped` | 0 |

64 samples over 64.0 s.

## Reading

- Video ran at the target rate with no network loss, no reassembly gaps and no decode-channel drops. The loopback path is clean, so nothing in this run exercises loss handling.
- Encode cost 3.0 ms p50 on the game's device, before the path sees the frame.
- The client presented every 17.4 ms p95 against an 8.33 ms refresh. That is the 60 fps stream landing on a 120 Hz MAILBOX swapchain; it is not a 60 Hz present interval.
- Audio arrived at 999.9 ms of audio per second, with no concealment. The stream is at rate; the playback cushion is not being asked to absorb a drift.
- Arrival lateness p95 of 2–3 ms is the loopback path plus the sender's own pipeline, not a LAN or WAN measurement.

## What this baseline does not answer

- Glass-to-glass latency.
- Behaviour under loss, queueing or a relay.
- Gameplay load versus a front-end.
- Any stage split uncontaminated by shared-GPU contention.

Phase 1 adds the clock probe and the v4 wire; Phase 2 adds the impairment rig and rate/FEC work.
