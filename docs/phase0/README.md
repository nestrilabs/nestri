# Phase 0 runbook — v2 baseline on one machine

Order matters. Each step has a check that fails loudly.

## Prerequisites

- Vulkan Video encode for the chosen codec (`VK_KHR_video_encode_h264` or `_h265`).
- A render node (`/dev/dri/renderD128` here).
- PipeWire.
- A Proton build under `~/.local/share/Steam/compatibilitytools.d` and `umu-run`.
- The game directory. This baseline used `/mnt/GAMES/CONTROLResonant`.

## Steps

```sh
# 1. Probe. Missing required lines stop the phase.
bash scripts/phase0/probe.sh | tee target/phase0/probe.txt

# 2. Build the host and install the implicit layer.
bash scripts/phase0/build-host.sh
bash scripts/phase0/install-layer.sh
NESCAPTURE_ENABLE=1 VK_LOADER_DEBUG=all vulkaninfo --summary 2>&1 | grep -i 'Inserted.*VK_LAYER_nescapture'

# 3. Hub: ticket and IPC sockets.
bash scripts/phase0/start-hub.sh

# 4. Audio capture. This is a separate process from the hub.
bash scripts/phase0/start-audio.sh

# 5. Game under nescope, with Proton-Wayland.
bash scripts/phase0/start-game.sh
# Expect: vkCreateDevice OK, pipeline ready, IPC connected in target/phase0/nescope.log.

# 6. The v2 reference client.
bash scripts/phase0/build-client.sh

# 7. One session.
bash scripts/phase0/run-session.sh 60

# 8. Baseline record and table. Delete the old record first; the client appends.
bash scripts/phase0/measure.sh
```

Stop order: client, game (`kill $(cat target/phase0/nescope.pid)`), audio, hub.

## Launch requirements that are easy to miss

- **`AMD_USERQ=0`.** With `AMD_USERQ=1` this RADV driver leaves Vulkan titles at ~0% CPU in `ntsync_schedule`, before `vkCreateDevice`.
- **Working directory.** Control Resonant resolves its data folder from the process cwd. Started from the repo root it looks for `W:/…/target/release/data`, finds no packs, and waits. `run-control.sh` changes into the game directory before `exec umu-run`.
- **Proton-Wineland plus `umu-run`.** `nescope` sets `WAYLAND_DISPLAY=nescope-0` and `PROTON_ENABLE_WAYLAND=1` on the child. Pressure-vessel may rewrite the display inside the container; check which compositor has the established sockets before blaming input.
- **The layer is implicit.** It loads into every Vulkan process; `NESCAPTURE_ENABLE=1` is the gate. Do not export it globally for unrelated work.
- **`NO_COLOR=1`.** Without it the hub's log contains ANSI escapes inside field names and `grep 'carrier=video'` silently fails.

## Checks

| Check | Meaning |
|---|---|
| `Inserted … "VK_LAYER_nescapture"` in loader debug | the layer will run |
| `vkCreateDevice OK` | the game created a Vulkan device through the layer |
| `pipeline ready — Some(H264) …` | the encoder is configured |
| `IPC connected → /tmp/nestri-video.sock` | frames reach the hub |
| `client connected … carrier="video"` ×4 | all four carriers, not just video |
| `audio_ms_per_s` near 1000 | audio is arriving at rate |
| `audio out` in the client log | the client opened an output device |

## Troubleshooting

- **No `vkCreateDevice`:** check `AMD_USERQ`, check cwd, check the loader inserted the layer, then smoke-test `vkcube` under the same nescope. A device from `vkcube` means the stack is good and the problem is Proton or the game.
- **No audio:** confirm `neswire` is running; the hub alone is silent. Check `pactl info` and that the game's sink is the default one `neswire` captures.
- **Video only:** read the hub log for all four `client connected` lines. One carrier missing ends the session by design.
- **`pgrep -f CONTROLResonant.exe` matches the launcher** before the game exists. Use layer log lines or the `S:\…` process path.
- **Never `pkill -f '<pattern>'`** from a command whose own command line contains the pattern; it kills the shell. Use pid files.

## Known limitations of this baseline

- Host and client share one GPU; encode and decode contend.
- Glass-to-glass is not measured: no shared clock between host and client in Phase 0.
- The loopback path has no loss, so nothing here exercises reassembly gaps, FEC or the rate controller.
