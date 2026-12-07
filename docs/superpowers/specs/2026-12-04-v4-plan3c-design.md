# v4 Plan 3C — Opus audio from neswire

> **Status:** accepted design. Implementation follows the task plan
> `docs/superpowers/plans/2026-12-04-v4-plan3c.md`.

**Goal:** a v4 client hears the host’s audio through `neswire`’s PipeWire sink,
with no second encoder, no per-client mixing and no A/V synchronization.

## Decisions

1. **`neswire` is the sole encoder.** It already owns a PipeWire sink and emits
   Opus packets on the audio IPC socket. `neshub` consumes those packets and
   forwards them; it does not capture, mix, resample or re-encode.
2. **One stream for every client.** Stereo, 48 kHz, 10 ms frames, 128 kbps
   total, Opus in-band FEC. A client that cannot decode stereo Opus gets no
   audio; video continues. There is no per-client layout or bitrate.
3. **No client-side volume or mute logic.** The OS mixer is the only volume
   control. The client decodes and plays at device rate (resampling if needed).
4. **No A/V sync.** Audio plays as it arrives; no audio clock is tied to video.
5. **No retransmits.** Missing packets use Opus in-band FEC for the previous
   frame and PLC for the rest. The same audio packet is never sent twice.
6. **Audio is automatic.** Every client with stereo Opus support receives the
   mix after handshake, regardless of which window it presents. It is one
   session mix, not a per-window stream.

## Wire

The existing `AudioStreamDescriptor` is used unchanged:

```text
stream_id, codec_id = CODEC_OPUS, sample_rate = 48000,
layout = stereo, frame_duration_us = 10000, config = Opus mapping, fec
```

`StreamAssigned` may name an audio descriptor with no window (window 0 on the
wire); the client accepts it without a window subscription. Audio media
packets carry `MediaKind::Audio`, the audio stream id, a sample position and a
frame sequence. No audio payload uses the reliable stream.

## `neswire`

- Defaults become `--packet-duration-ms 10`, `--channels 2`,
  `--bitrate-per-channel 64` (128 kbps total).
- Enable `OPUS_SET_INBAND_FEC_REQUEST` and a conservative expected-loss
  setting; keep complexity at 10 and signal type music.
- Send one `AudioConfig` IPC datagram at startup (sample rate, channels,
  layout, frame duration, bitrate, FEC expected loss) so `neshub` does not
  duplicate CLI values. It is a control datagram on the audio socket, not an
  Opus frame.

## `neshub`

- Start the audio IPC listener on the v4 compositor path. Parse `AudioConfig`
  and the Opus frames; reject frames for another codec or layout.
- Own one `AudioStreamDescriptor` and one stream id. On client handshake,
  emit `StreamAssigned` for audio; no subscription is required.
- For each Opus packet build one `MediaHeader { kind: Audio, stream, sample
  position, frame sequence }` and emit one `V4Output::Audio` per connected
  client that advertised stereo Opus. The same bytes go to every client; no
  second encode and no per-client queue beyond the existing client output
  queue.
- A client without stereo Opus gets no audio assignment; video is unaffected.

## `nesvideo`

- Accept an audio `StreamAssigned` with no window subscription and store its
  descriptor.
- Feed `ClientOutput::Audio` payloads to an Opus decoder. Decode with in-band
  FEC when the previous packet is missing; use PLC for remaining loss.
- Play through the default output device; resample if the device is not
  48 kHz. No volume/mute control, no audio UI beyond the existing stats.
- Drop audio when no output device is available, with one warning; video
  continues.

## Acceptance

- `neswire` + `neshub` + `nesvideo` on the same host: stereo audio is audible
  and matches the host mix.
- A dropped Opus packet is recovered by in-band FEC or concealed by PLC; no
  packet is retransmitted.
- Two clients receive the same stream; no second encoder is created.
- A client without stereo Opus receives no audio but keeps video.
- Suite passes; live audio evidence is recorded, with headless/no-device
  limitations disclosed.
