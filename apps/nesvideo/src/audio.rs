//! v4 audio playback: one Opus sink for the session mix.
//!
//! The v4 core hands audio to the presentation as whole Opus packets, one per
//! `V4Event::Audio`. A session has at most one audio mix, so this module owns
//! one sink for the driver: a queue into `nesclient::spawn_audio_decode`, the
//! decode thread's handle, and the descriptor the host assigned.
//!
//! Playback itself is the v2 path's decoder, reused rather than copied. It
//! already derives its depth from the device period plus one packet of network
//! allowance, trims past the ceiling, counts underruns and resamples to the
//! device rate. v4 adds only what differs: the descriptor is adopted lazily
//! from a windowless assignment, packets for any other stream are dropped, and
//! a new assignment replaces the sink. There is no volume, mute, UI or A/V
//! synchronization here.

use nesclient::{AudioDecodeHandle, AudioStartError, spawn_audio_decode};
use nesprotocol::v4::audio::{AudioStreamDescriptor, CODEC_OPUS, ChannelLayout};
use nesprotocol::v4::ids::StreamId;
use tokio::sync::mpsc;

/// Encoded packets allowed to wait for the decode thread. The v2 client's
/// depth: a burst tolerance, not a latency budget, because the thread drains
/// at 48 kHz and the device buffer in front of it is what playback depth is
/// measured from.
const AUDIO_QUEUE_DEPTH: usize = 128;

/// Why the session mix could not be played.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AudioSetupError {
    /// The host assigned something other than 48 kHz stereo Opus. The client
    /// advertised only stereo Opus, so this is a broken or hostile host and
    /// the audio is dropped rather than decoded as noise.
    #[error("assigned audio is not 48 kHz stereo Opus")]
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
    /// Encoded Opus packets on their way to the decode thread.
    encoded: mpsc::Sender<Vec<u8>>,
    /// Stops the decode thread when this sink is replaced or the session ends.
    handle: AudioDecodeHandle,
}

impl V4AudioPlayback {
    /// Start the shared decoder for `descriptor`, with an injectable spawn so
    /// the no-device path can be tested without a sound card.
    fn start_with<F>(descriptor: &AudioStreamDescriptor, spawn: F) -> Result<Self, AudioSetupError>
    where
        F: FnOnce(mpsc::Receiver<Vec<u8>>) -> Result<AudioDecodeHandle, AudioStartError>,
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
    /// for stereo at 48 kHz; accepting a different rate or layout would play
    /// noise, so it is a typed error rather than a guess.
    fn check_descriptor(descriptor: &AudioStreamDescriptor) -> Result<(), AudioSetupError> {
        if descriptor.codec_id == CODEC_OPUS
            && descriptor.sample_rate == 48_000
            && descriptor.channels == 2
            && descriptor.layout == ChannelLayout::Stereo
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
        match self.adopt_with(descriptor, spawn_audio_decode) {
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
        F: FnOnce(mpsc::Receiver<Vec<u8>>) -> Result<AudioDecodeHandle, AudioStartError>,
    {
        if self.assignment.as_ref() == Some(descriptor) {
            return Ok(false);
        }

        self.stop();
        self.assignment = Some(descriptor.clone());
        match V4AudioPlayback::start_with(descriptor, spawn) {
            Ok(playback) => {
                self.playback = Some(playback);
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    /// Hand one Opus payload to the decoder.
    ///
    /// Returns false when there is no adopted assignment, the payload names a
    /// different stream, or the decoder queue is full. All three drop the
    /// packet rather than add latency: audio has no retransmission.
    pub fn push(&mut self, stream: StreamId, data: &[u8]) -> bool {
        match (&self.assignment, self.playback.as_ref()) {
            (Some(_), Some(playback)) => {
                route_audio(Some(playback.stream), Some(&playback.encoded), stream, data)
            }
            _ => false,
        }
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

/// Queue one payload for `assigned`'s decoder.
///
/// Split out so routing is testable with a fake receiver: the sink itself needs
/// a real device, but deciding *whether* and *where* a packet goes does not.
fn route_audio(
    assigned: Option<StreamId>,
    encoded: Option<&mpsc::Sender<Vec<u8>>>,
    stream: StreamId,
    data: &[u8],
) -> bool {
    let (Some(assigned), Some(encoded)) = (assigned, encoded) else {
        return false;
    };
    if assigned != stream {
        return false;
    }
    encoded.try_send(data.to_vec()).is_ok()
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

    fn no_device(_encoded: mpsc::Receiver<Vec<u8>>) -> Result<AudioDecodeHandle, AudioStartError> {
        Err(AudioStartError::NoOutputDevice)
    }

    /// A payload for the adopted stream goes straight to the decoder queue.
    #[test]
    fn a_payload_is_routed_to_the_decoder_sink() {
        let (encoded, mut received) = mpsc::channel(AUDIO_QUEUE_DEPTH);
        assert!(route_audio(Some(11), Some(&encoded), 11, b"opus"));
        assert_eq!(received.try_recv(), Ok(b"opus".to_vec()));
    }

    /// Nothing is routed before an assignment, and a packet for another stream
    /// is dropped rather than played into the mix.
    #[test]
    fn nothing_is_routed_before_an_assignment() {
        let (encoded, mut received) = mpsc::channel(AUDIO_QUEUE_DEPTH);
        assert!(!route_audio(None, Some(&encoded), 11, b"opus"));
        assert!(received.try_recv().is_err());

        let mut audio = V4Audio::new();
        assert!(!audio.push(11, b"opus"), "no descriptor was adopted");
        assert!(audio.assignment.is_none());

        assert!(!route_audio(Some(11), Some(&encoded), 12, b"other stream"));
        assert!(received.try_recv().is_err());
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
        assert!(!audio.push(11, b"opus"), "audio is dropped, not fatal");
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
    }
}
