# v4 Plan 3C acceptance — Opus audio

Date: 2026-12-07 UTC. Worktree `v4-core`, commit `16db5ab` plus this record.

## Scope accepted

`neswire` is the only audio encoder. `neshub` reads its audio IPC, assigns one
stereo Opus stream to audio-capable clients, and forwards each packet once.
`nesvideo` decodes and plays the mix. There is no host mixing, per-client
bitrate/layout, volume/mute, microphone return or A/V synchronization.

## Build and suites

- `cargo test --workspace`: **1573 passed, 0 failed, 29 ignored** across all
  targets (`/tmp/task3c/workspace-final.log`).
- Crate totals: `nesprotocol` 242; `neswire` 16; `nessession` 33 + 1 loopback;
  `nesclient` 118 + 1 integration; `neshub` 326 passed / 5 ignored;
  `nesvideo` 224 lib + 8 bin; `nescope` 97.
- `cargo check --workspace --all-targets`: pass.
- `cargo fmt` clean on the touched crates; the only workspace fmt drift is the
  pre-existing `apps/nesinit/src/services.rs`.

## Live run

Host: `nestripc-1`, PipeWire/Pulse, RX 9060 XT, 48 kHz.

1. `nescope --socket task3c-wayland --width 1280 --height 720 --fps 60
   --render-device /dev/dri/renderD128`
2. `neshub --v4 --relay none --audio-ipc /tmp/task3c/audio.sock ...`
3. `neswire --ipc-path /tmp/task3c/audio.sock`
4. `nesvideo --v4 --ticket <ticket> --window 1 --bitrate-kbps 3500 --codec h265`

Observed in the host log:

```text
neshub::v4::audio_ipc: the encoder described its audio stream
  sample_rate=48000 channels=2 frame_duration_us=10000 bitrate_kbps=128
  fec_expected_loss=10
neshub::v4::host: the v4 host is forwarding audio frame_seq=0
  sample_position=1200 bytes=53 clients=0
```

Observed in the client log:

```text
nesclient::audio: audio out: 2 channel(s) at 48000 Hz, F32
```

A 5 s, 440 Hz stereo tone was played into the `neswire` sink while the client
was running. The default sink monitor was recorded with `parec` at 48 kHz
stereo float; the capture had **RMS 0.0597, peak 0.699** over 393,216 samples.
That is the client's decoder output, not the tone injected into the source
sink, so the decode/playback path is demonstrated end to end.

## FEC and loss

Unit test `a_real_libopus_packet_recovers_the_previous_frame` encodes a real
Opus packet with in-band FEC and decodes the missing previous frame from it.
Gap handling is unit-tested for one-frame recovery, N−1 PLC frames, failed-FEC
fallback and duplicate/reordered drops. No live packet-loss injection was run;
the network path has no loss shaper in this acceptance.

## Multi-client and capability

One encoded datagram is shared by two audio clients in `nessession`/`neshub`
tests; a non-stereo profile receives no assignment and no datagrams. The
multi-window client names exactly one audio owner; other presenters and the
catalog connection advertise no stereo bit and open no sink. Live two-client
audio was not run.

## Known limits

- FEC mode is libopus hybrid/SILK at 10% expected loss; CELT and FEC are
  mutually exclusive, and a stream without LBRR is counted on the FEC path
  because libopus does not report redundancy presence. PLC remains separate.
- No `frame_seq` loss injection was performed on a real lossy network.
- No volume/mute UI by decision; the OS mixer is the only level control.
- Audio never syncs to video; audio starts when its first packet arrives.
- If the multi-window audio owner closes, audio stays off until relaunch; this
  is recorded in the plan.
- Headless/no-output-device behaviour is unit-tested (typed `NoOutputDevice`,
  video continues), not run on a machine without an output device.
