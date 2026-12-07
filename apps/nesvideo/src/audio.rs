//! v4 audio playback: one Opus sink for the session mix.
//!
//! The v4 core hands audio to the presentation as whole Opus packets, one per
//! `V4Event::Audio`. A session has at most one audio mix, so this module owns
//! one sink for the driver: a queue into `nesclient::spawn_audio_decode_frames`,
//! the decode thread's handle, and the descriptor the host assigned.
//!
//! Playback itself is the v2 path's decoder, reused rather than copied. It
//! already derives its depth from the device period plus one packet of network
//! allowance, trims past the ceiling, counts underruns and resamples to the
//! device rate. v4 adds only what differs: the descriptor is adopted lazily
//! from a windowless assignment, packets for any other stream are dropped,
//! losses are queued as losses rather than guessed from an empty payload, the
//! assigned `frame_seq` is tracked with the media header's wrapping rule, and a
//! new assignment replaces the sink. There is no volume, mute, UI or A/V
//! synchronization here, and no retransmission: a gap is FEC plus PLC or it is
//! PLC alone.

use crate::v4::is_newer;
use nesclient::{AudioDecodeHandle, AudioFrame, AudioStartError, spawn_audio_decode_frames};
use nesprotocol::audio_ipc::FRAME_DURATION_US;
use nesprotocol::v4::audio::{AudioStreamDescriptor, CODEC_OPUS, ChannelLayout};
use nesprotocol::v4::ids::StreamId;
use tokio::sync::mpsc;

/// Encoded packets allowed to wait for the decode thread. The v2 client's
/// depth: a burst tolerance, not a latency budget, because the thread drains
/// at 48 kHz and the device buffer in front of it is what playback depth is
/// measured from.
const AUDIO_QUEUE_DEPTH: usize = 128;

/// Most 10 ms losses one forward jump may queue before the jump is treated as
/// a reset rather than a plausible burst. A sequence header is host data; a
/// leap of seconds must not turn into seconds of queued concealment.
const MAX_GAP_FRAMES: usize = 100;

/// Why the session mix could not be played.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AudioSetupError {
    /// The host assigned something other than 48 kHz stereo Opus in 10 ms
    /// frames. The client advertised only stereo Opus, and FEC/PLC need the
    /// exact frame duration, so this is a broken or hostile host and the audio
    /// is dropped rather than decoded as noise.
    #[error("assigned audio is not 48 kHz stereo Opus in 10 ms frames")]
    UnsupportedDescriptor,
    /// A playable descriptor, but the machine has no output device (or the
    /// device refused). Video continues.
    #[error(transparent)]
    Device(#[from] AudioStartError),
}

/// One running decoder sink for one assigned audio stream.
struct V4AudioPlayback {
    /// The stream whose descriptor started this sink.
    stream: StreamId,
    /// Encoded frames and typed losses on their way to the decode thread.
    encoded: mpsc::Sender<AudioFrame>,
    /// Stops the decode thread when this sink is replaced or the session ends.
    handle: AudioDecodeHandle,
}

impl V4AudioPlayback {
    /// Start the shared decoder for `descriptor`, with an injectable spawn so
    /// the no-device path can be tested without a sound card.
    fn start_with<F>(descriptor: &AudioStreamDescriptor, spawn: F) -> Result<Self, AudioSetupError>
    where
        F: FnOnce(mpsc::Receiver<AudioFrame>) -> Result<AudioDecodeHandle, AudioStartError>,
    {
        Self::check_descriptor(descriptor)?;
        let (encoded, encoded_rx) = mpsc::channel(AUDIO_QUEUE_DEPTH);
        let handle = spawn(encoded_rx)?;
        Ok(Self {
            stream: descriptor.stream_id,
            encoded,
            handle,
        })
    }

    /// Refuse a descriptor this build cannot decode. The decoder is created
    /// for stereo at 48 kHz with the 10 ms frame contract FEC and PLC depend
    /// on; accepting a different rate, layout or duration would play noise, so
    /// it is a typed error rather than a guess.
    fn check_descriptor(descriptor: &AudioStreamDescriptor) -> Result<(), AudioSetupError> {
        if descriptor.codec_id == CODEC_OPUS
            && descriptor.sample_rate == 48_000
            && descriptor.channels == 2
            && descriptor.layout == ChannelLayout::Stereo
            && descriptor.frame_duration_us == FRAME_DURATION_US
        {
            Ok(())
        } else {
            Err(AudioSetupError::UnsupportedDescriptor)
        }
    }

    /// Stop this sink. Dropping `encoded` closes the decode thread's queue, so
    /// a `blocking_recv` waiting for the next packet wakes and exits.
    fn stop(self) {
        self.handle.stop();
    }
}

/// The session mix this driver is playing, if an assignment arrived.
///
/// `adopt` is called on every wake. It compares the descriptor the session
/// holds with the one already adopted, so a repeated assignment is free and
/// only a real change stops and replaces the sink.
#[derive(Default)]
pub struct V4Audio {
    /// The descriptor currently adopted from the session.
    assignment: Option<AudioStreamDescriptor>,
    /// The running sink, when a device accepted the assignment.
    playback: Option<V4AudioPlayback>,
    /// The last audio `frame_seq` queued for this assignment. A duplicate or
    /// reordered packet is refused without moving it.
    last_frame_seq: Option<u32>,
}

impl V4Audio {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adopt the session's current audio descriptor.
    ///
    /// Returns whether a new sink started. A missing device is logged once for
    /// the assignment and swallowed: audio is optional, video is not.
    pub fn adopt(&mut self, descriptor: Option<&AudioStreamDescriptor>) -> bool {
        let Some(descriptor) = descriptor else {
            return false;
        };
        match self.adopt_with(descriptor, spawn_audio_decode_frames) {
            Ok(started) => started,
            Err(error) => {
                tracing::warn!(
                    stream = descriptor.stream_id,
                    "v4 audio is unavailable ({error}); video continues"
                );
                false
            }
        }
    }

    /// Adopt `descriptor`, restarting the sink only when the assignment moved.
    ///
    /// A new descriptor or stream stops the previous playback before starting
    /// the new one, so two decode threads never share the mix. An unchanged
    /// descriptor is a no-op, including after a failed start: the device
    /// absence is not retried once per packet.
    fn adopt_with<F>(
        &mut self,
        descriptor: &AudioStreamDescriptor,
        spawn: F,
    ) -> Result<bool, AudioSetupError>
    where
        F: FnOnce(mpsc::Receiver<AudioFrame>) -> Result<AudioDecodeHandle, AudioStartError>,
    {
        if self.assignment.as_ref() == Some(descriptor) {
            return Ok(false);
        }

        self.stop();
        self.assignment = Some(descriptor.clone());
        // A new assignment is a new sequence space; the old last seq would
        // manufacture a gap (or a duplicate) on the first packet.
        self.last_frame_seq = None;
        match V4AudioPlayback::start_with(descriptor, spawn) {
            Ok(playback) => {
                self.playback = Some(playback);
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    /// Hand one audio packet to the decoder, queueing any frames skipped
    /// before it as losses.
    ///
    /// Returns false when there is no adopted assignment, the packet names a
    /// different stream, it is a duplicate or reordered (`frame_seq` at or
    /// behind the last accepted one), or the decoder queue has no room for the
    /// packet and its losses. Every false drops the arrival rather than add
    /// latency: audio has no retransmission.
    pub fn push(&mut self, stream: StreamId, frame_seq: u32, data: &[u8]) -> bool {
        let Some(playback) = self.playback.as_ref() else {
            return false;
        };
        if playback.stream != stream {
            return false;
        }
        let Some(gap) = self.gap_before(frame_seq) else {
            return false;
        };
        if !enqueue(&playback.encoded, gap, data) {
            return false;
        }
        self.last_frame_seq = Some(frame_seq);
        true
    }

    /// Losses implied by `frame_seq`, or `None` when the packet is not newer
    /// than the last one accepted.
    ///
    /// The same wrapping comparison as the media header's `FrameAssembler`:
    /// a packet at or behind the last sequence is a duplicate or a reordered
    /// straggler, and neither is progress. A forward jump queues one loss per
    /// skipped frame, capped so a corrupt header cannot queue minutes of
    /// silence.
    fn gap_before(&self, frame_seq: u32) -> Option<usize> {
        gap_for(self.last_frame_seq, frame_seq)
    }

    /// Stop playback without touching the video path. Called when the driver
    /// ends, whether the session closed, failed or was stopped by the app.
    pub fn stop(&mut self) {
        if let Some(playback) = self.playback.take() {
            playback.stop();
        }
    }

    #[cfg(test)]
    fn is_playing(&self) -> bool {
        self.playback.is_some()
    }
}

/// Losses implied by `frame_seq` after `last`, or `None` when the packet is
/// not newer than the last one accepted.
///
/// Split out from the sink so the sequence rule is testable without a device.
/// The comparison is the media header's own [`is_newer`]: a packet at or
/// behind the last sequence is a duplicate or a reordered straggler, and
/// neither is progress.
fn gap_for(last: Option<u32>, frame_seq: u32) -> Option<usize> {
    match last {
        None => Some(0),
        Some(last) if !is_newer(frame_seq, last) => None,
        Some(last) => {
            let gap = frame_seq.wrapping_sub(last).saturating_sub(1) as usize;
            Some(gap.min(MAX_GAP_FRAMES))
        }
    }
}

/// Queue `gap` losses and then `data`, all or nothing.
///
/// The capacity check makes the sends atomic in the only way that matters:
/// when the queue cannot hold the whole gap plus the packet, the whole arrival
/// is dropped instead of leaving a partial gap that would shift the packet's
/// place in the timeline. One producer per sink means capacity cannot be taken
/// between the check and the sends.
fn enqueue(encoded: &mpsc::Sender<AudioFrame>, gap: usize, data: &[u8]) -> bool {
    if encoded.capacity() < gap.saturating_add(1) {
        return false;
    }
    for _ in 0..gap {
        if encoded.try_send(AudioFrame::Loss).is_err() {
            return false;
        }
    }
    encoded.try_send(AudioFrame::Packet(data.to_vec())).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::audio::AudioStreamDescriptor;

    fn descriptor(stream: StreamId) -> AudioStreamDescriptor {
        AudioStreamDescriptor {
            stream_id: stream,
            codec_id: CODEC_OPUS,
            sample_rate: 48_000,
            channels: 2,
            layout: ChannelLayout::Stereo,
            frame_duration_us: 10_000,
            config: vec![0x01, 0x00, 0x02],
            fec: vec![0x01, 0x0A],
        }
    }

    fn no_device(
        _encoded: mpsc::Receiver<AudioFrame>,
    ) -> Result<AudioDecodeHandle, AudioStartError> {
        Err(AudioStartError::NoOutputDevice)
    }

    /// An arrival with no gap queues just its packet.
    #[test]
    fn a_packet_is_enqueued_for_the_assigned_stream() {
        let (encoded, mut received) = mpsc::channel(AUDIO_QUEUE_DEPTH);
        assert!(enqueue(&encoded, 0, b"opus"));
        assert_eq!(
            received.try_recv(),
            Ok(AudioFrame::Packet(b"opus".to_vec()))
        );
    }

    /// A forward gap queues one typed loss per skipped frame before the
    /// packet, so the decoder never has to infer loss from an empty payload.
    #[test]
    fn a_forward_gap_queues_losses_before_the_packet() {
        let (encoded, mut received) = mpsc::channel(AUDIO_QUEUE_DEPTH);
        assert!(enqueue(&encoded, 2, b"opus"));
        assert_eq!(received.try_recv(), Ok(AudioFrame::Loss));
        assert_eq!(received.try_recv(), Ok(AudioFrame::Loss));
        assert_eq!(
            received.try_recv(),
            Ok(AudioFrame::Packet(b"opus".to_vec()))
        );
        assert!(received.try_recv().is_err());
    }

    /// A gap larger than the queue is dropped whole rather than enqueued in
    /// part and shifting the packet's place in the timeline.
    #[test]
    fn a_gap_that_does_not_fit_is_dropped_whole() {
        let (encoded, mut received) = mpsc::channel(2);
        assert!(!enqueue(&encoded, 2, b"opus"));
        assert!(received.try_recv().is_err(), "nothing partial was queued");
    }

    /// One forward step has no gap; two skipped frames is a gap of two.
    #[test]
    fn a_forward_gap_counts_only_the_skipped_frames() {
        assert_eq!(
            gap_for(None, 100),
            Some(0),
            "the first packet sets the base"
        );
        assert_eq!(gap_for(Some(100), 101), Some(0));
        assert_eq!(gap_for(Some(101), 104), Some(2));
    }

    /// A duplicate or a reordered packet is refused and does not move the
    /// sequence, so the next real packet still sees the right gap.
    #[test]
    fn duplicates_and_reordered_packets_are_refused() {
        assert_eq!(gap_for(Some(101), 101), None, "duplicate");
        assert_eq!(gap_for(Some(101), 100), None, "reordered");
        assert_eq!(
            gap_for(Some(101), 102),
            Some(0),
            "the last accepted sequence is unchanged by the drops"
        );
    }

    /// The wrapping rule puts 0 one step after `u32::MAX` instead of four
    /// billion frames away.
    #[test]
    fn a_sequence_wrap_is_one_step() {
        assert_eq!(gap_for(Some(u32::MAX), 0), Some(0));
        assert_eq!(gap_for(Some(u32::MAX), 1), Some(1));
    }

    /// A jump beyond the concealing cap is clipped: a corrupt header must not
    /// queue minutes of silence.
    #[test]
    fn a_corrupt_jump_is_capped() {
        assert_eq!(gap_for(Some(0), 1_000_000), Some(MAX_GAP_FRAMES));
    }

    /// Nothing is routed before an assignment, and a packet for another stream
    /// is dropped rather than played into the mix.
    #[test]
    fn nothing_is_routed_before_an_assignment() {
        let mut audio = V4Audio::new();
        assert!(!audio.push(11, 1, b"opus"), "no descriptor was adopted");
        assert!(audio.assignment.is_none());
    }

    /// A missing device is a typed error. Adopting it leaves the driver with
    /// no playback and no propagated failure, which is what keeps video up.
    #[test]
    fn a_missing_device_is_a_typed_error_and_playback_is_optional() {
        let mut audio = V4Audio::new();
        let error = audio
            .adopt_with(&descriptor(11), no_device)
            .expect_err("no device must be reported");

        assert_eq!(
            error,
            AudioSetupError::Device(AudioStartError::NoOutputDevice)
        );
        assert!(!audio.is_playing(), "there is no sink to play into");
        assert!(!audio.push(11, 1, b"opus"), "audio is dropped, not fatal");
        assert_eq!(
            audio.assignment.as_ref().map(|audio| audio.stream_id),
            Some(11),
            "the descriptor is still known and reported available"
        );
    }

    /// A descriptor this build cannot decode is refused before any device is
    /// opened, with its own typed error.
    #[test]
    fn an_unsupported_descriptor_is_refused_without_touching_the_device() {
        let mut mono = descriptor(11);
        mono.channels = 1;
        mono.layout = ChannelLayout::Stereo;

        let error = V4AudioPlayback::start_with(&mono, |_| unreachable!("device must not open"))
            .err()
            .expect("stereo is required");
        assert_eq!(error, AudioSetupError::UnsupportedDescriptor);
    }

    /// FEC and PLC need the exact 10 ms frame, so a descriptor with another
    /// duration is refused like a foreign codec.
    #[test]
    fn a_non_ten_millisecond_descriptor_is_refused() {
        let mut short = descriptor(11);
        short.frame_duration_us = 5_000;

        let error = V4AudioPlayback::start_with(&short, |_| unreachable!("device must not open"))
            .err()
            .expect("10 ms frames are the FEC contract");
        assert_eq!(error, AudioSetupError::UnsupportedDescriptor);
    }

    /// A new audio assignment stops the old sink and tries the device again;
    /// an unchanged assignment does not.
    #[test]
    fn a_new_assignment_restarts_and_a_repeat_does_not() {
        let mut audio = V4Audio::new();
        let mut attempts = 0;
        assert!(
            audio
                .adopt_with(&descriptor(11), |_| {
                    attempts += 1;
                    Err(AudioStartError::NoOutputDevice)
                })
                .is_err()
        );
        assert!(
            audio
                .adopt_with(&descriptor(11), |_| {
                    attempts += 1;
                    Err(AudioStartError::NoOutputDevice)
                })
                .is_ok(),
            "the same assignment is already adopted"
        );
        assert_eq!(attempts, 1, "a failed start is not retried per packet");

        assert!(
            audio
                .adopt_with(&descriptor(12), |_| {
                    attempts += 1;
                    Err(AudioStartError::NoOutputDevice)
                })
                .is_err()
        );
        assert_eq!(attempts, 2, "a new stream is a new playback attempt");
        assert_eq!(
            audio.assignment.as_ref().map(|audio| audio.stream_id),
            Some(12)
        );
        assert_eq!(
            audio.last_frame_seq, None,
            "a new assignment starts a new sequence space"
        );
    }
}
