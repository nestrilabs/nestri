//! The pre-encoded encoder a Plan 2A host session runs on.
//!
//! In 2A the layer encodes and `neshub` only carries bytes: there is no
//! encoder here to configure, and asking one to encode would mean encoding a
//! second time. So the host's [`EncoderFactory`] hands out encoders that read
//! the newest frame the capture loop published into an [`EncodedSlot`], and
//! forward the two properties a session may still change — bitrate and
//! keyframe requests — to the layer over [`CaptureCommands`].
//!
//! Refusals are deliberate. A session whose profile names a codec other than
//! the one the capture produces is refused rather than attached to bytes its
//! client cannot decode; PyroWave is refused outright until a v4 PyroWave
//! framing and decoder exist, rather than pretending its bytes are H.264.

// The v4 host that consumes these lands in a later task; until it does, a
// non-test build has no caller for them. Every item below is exercised by the
// unit tests, so this is not a place to hide untested code.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use nesprotocol::v4::codec::CODEC_ID_PYROWAVE;
use nesprotocol::v4::control::ClientProfile;
use nesprotocol::v4::ids::WindowId;
use nessession::{CapturedFrame, EncodeError, EncodedFrame, EncoderFactory, FrameEncoder};

/// What a session may still ask the layer to change after negotiation.
///
/// The layer owns the encoder, so the host cannot answer either request
/// locally: it has to reach `nescapture` over its command socket. Implementors
/// must not block — this is called from the host loop — so the sink is a
/// channel sender or a non-blocking datagram socket, never a synchronous write
/// to a peer that may have stopped reading.
pub trait CaptureCommands: Send {
    /// Ask the layer for a keyframe at its next opportunity.
    fn request_keyframe(&self);

    /// Set the layer encoder's target bitrate, in kbit/s.
    fn set_bitrate_kbps(&self, kbps: u32);
}

/// The command sink shared by every encoder one factory creates.
///
/// `Mutex<Box<dyn CaptureCommands>>` rather than `Arc<dyn CaptureCommands +
/// Sync>`: the trait is `Send` only because a sink may wrap a
/// `std::sync::mpsc::Sender`, which is `Send` but not `Sync`. Wrapping it in a
/// mutex makes the shared handle `Send + Sync`, so the factory and its
/// encoders can move to another thread with the host session. The lock is
/// touched twice per session, not per frame.
struct Sink {
    commands: Mutex<Box<dyn CaptureCommands>>,
}

impl Sink {
    fn new(commands: impl CaptureCommands + 'static) -> Self {
        Self {
            commands: Mutex::new(Box::new(commands)),
        }
    }

    /// The sink is a leaf that owns no invariant this module relies on, so a
    /// panicking implementation must not wedge every later command behind a
    /// poisoned lock.
    fn lock(&self) -> MutexGuard<'_, Box<dyn CaptureCommands>> {
        self.commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn request_keyframe(&self) {
        self.lock().request_keyframe();
    }

    fn set_bitrate_kbps(&self, kbps: u32) {
        self.lock().set_bitrate_kbps(kbps);
    }
}

/// The newest encoded frame for one window, written by the capture loop and
/// read by that window's session encoders.
///
/// Cloning an `EncodedSlot` gives another handle to the same cell; the capture
/// loop keeps one, the factory keeps one, and each encoder keeps one. A read
/// clones the frame rather than taking it, because several clients may hold a
/// session on the same window and all of them send the same encoded bytes.
#[derive(Debug, Clone, Default)]
pub struct EncodedSlot {
    frame: Arc<Mutex<Option<EncodedFrame>>>,
}

impl EncodedSlot {
    /// An empty slot: no frame published yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the slot's frame with `frame`.
    ///
    /// A later publish overwrites an unread frame. The client keeps its last
    /// picture, and a stale frame sent as if it were new would only add
    /// latency behind the newer one.
    pub fn publish(&self, frame: EncodedFrame) {
        *self.lock() = Some(frame);
    }

    /// Forget the frame, so the next encode fails instead of repeating it.
    ///
    /// Used when a capture source goes away: a duplicate of the last picture
    /// presented as a new frame is worse than no frame.
    pub fn clear(&self) {
        *self.lock() = None;
    }

    fn newest(&self) -> Option<EncodedFrame> {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Option<EncodedFrame>> {
        self.frame
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Creates one pre-encoded encoder per session on the window the layer
/// captures.
///
/// Plan 2A captures exactly one window, so construction takes that window and
/// its codec. The slot map is already keyed by window so a later multi-window
/// capture adds entries without changing [`EncoderFactory`]'s shape.
pub struct PreEncodedFactory {
    /// The codec the layer's IPC frames carry. A profile must name this codec;
    /// the host cannot transcode.
    codec_id: u16,
    slots: BTreeMap<WindowId, EncodedSlot>,
    sink: Arc<Sink>,
}

impl PreEncodedFactory {
    /// A factory for the one window the layer captures, whose frames are
    /// `codec_id`, with `commands` as the layer's command sink.
    ///
    /// The codec is a constructor argument because the refusal has to happen
    /// at subscription time, before any frame arrives: the factory cannot wait
    /// to learn the codec from the first datagram and still refuse an
    /// incompatible profile before it is negotiated.
    pub fn new(window: WindowId, codec_id: u16, commands: impl CaptureCommands + 'static) -> Self {
        let mut slots = BTreeMap::new();
        slots.insert(window, EncodedSlot::new());
        Self {
            codec_id,
            slots,
            sink: Arc::new(Sink::new(commands)),
        }
    }

    /// The slot the capture loop publishes this window's frames into.
    ///
    /// `None` for a window this factory does not capture, so the caller cannot
    /// publish frames no session can ever be attached to.
    pub fn slot(&self, window: WindowId) -> Option<EncodedSlot> {
        self.slots.get(&window).cloned()
    }
}

impl EncoderFactory for PreEncodedFactory {
    fn create(
        &mut self,
        profile: &ClientProfile,
        window: WindowId,
    ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
        if profile.codec_id == CODEC_ID_PYROWAVE || self.codec_id == CODEC_ID_PYROWAVE {
            // Checked before the codec comparison so a PyroWave request always
            // learns the real reason. The bytes exist; the v4 framing and the
            // client-side decoder do not, and sending PyroWave under another
            // codec id would decode to noise.
            return Err(EncodeError::Refused {
                reason: "PyroWave has no v4 framing in Plan 2A; no v4 PyroWave decoder exists yet"
                    .to_owned(),
            });
        }

        if profile.codec_id != self.codec_id {
            return Err(EncodeError::Refused {
                reason: format!(
                    "profile asks for codec id {} but the layer captures codec id {}",
                    profile.codec_id, self.codec_id
                ),
            });
        }

        let slot = self
            .slots
            .get(&window)
            .cloned()
            .ok_or_else(|| EncodeError::Refused {
                reason: format!("window {window} is not captured by this factory"),
            })?;

        Ok(Box::new(EncodedSlotEncoder {
            slot,
            sink: Arc::clone(&self.sink),
        }))
    }
}

/// One session's view of the layer's already-encoded output.
///
/// It does not encode: the layer did that. It hands the session the newest
/// frame and forwards the two post-negotiation changes to the layer.
pub struct EncodedSlotEncoder {
    slot: EncodedSlot,
    sink: Arc<Sink>,
}

impl FrameEncoder for EncodedSlotEncoder {
    fn encode(&mut self, _frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
        // `CapturedFrame::bytes` is empty on this path: capture already encoded
        // the picture, so the frame's payload is the slot's, not the input's.
        let frame = self.slot.newest().ok_or_else(|| EncodeError::Failed {
            reason: "no encoded frame has been published for this window".to_owned(),
        })?;

        Ok(vec![frame])
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError> {
        self.sink.set_bitrate_kbps(kbps);
        Ok(())
    }

    fn request_keyframe(&mut self) -> Result<(), EncodeError> {
        self.sink.request_keyframe();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::codec::{CODEC_ID_H264, CODEC_ID_H265, CODEC_ID_PYROWAVE};
    use nesprotocol::v4::control::{AUDIO_LAYOUT_STEREO, ClientProfile};
    use std::sync::{Arc, Mutex};

    const WINDOW: WindowId = 1;

    /// One call the encoder adapter made on the layer.
    #[derive(Debug, PartialEq, Eq)]
    enum Command {
        Keyframe,
        Bitrate(u32),
    }

    /// A command sink that records instead of sending.
    #[derive(Default)]
    struct RecordingCommands {
        seen: Arc<Mutex<Vec<Command>>>,
    }

    impl RecordingCommands {
        fn new() -> (Self, Arc<Mutex<Vec<Command>>>) {
            let seen = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    seen: Arc::clone(&seen),
                },
                seen,
            )
        }
    }

    impl CaptureCommands for RecordingCommands {
        fn request_keyframe(&self) {
            self.seen
                .lock()
                .expect("unpoisoned")
                .push(Command::Keyframe);
        }

        fn set_bitrate_kbps(&self, kbps: u32) {
            self.seen
                .lock()
                .expect("unpoisoned")
                .push(Command::Bitrate(kbps));
        }
    }

    fn profile(codec_id: u16) -> ClientProfile {
        ClientProfile {
            codec_id,
            bit_depth: 8,
            chroma: 0,
            width: 1920,
            height: 1080,
            fps: 60,
            initial_bitrate_kbps: 8_000,
            audio_layouts: AUDIO_LAYOUT_STEREO,
        }
    }

    fn captured() -> CapturedFrame {
        CapturedFrame {
            window: WINDOW,
            seq: 9,
            width: 1920,
            height: 1080,
            sent_us: 9_000,
            bytes: Vec::new(),
        }
    }

    fn encoded(keyframe: bool) -> EncodedFrame {
        EncodedFrame {
            data: vec![b"first packet".to_vec(), b"second packet".to_vec()],
            keyframe,
        }
    }

    #[test]
    fn a_published_frame_is_returned_by_the_session_encoder() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, commands);
        let slot = factory
            .slot(WINDOW)
            .expect("the factory captures this window");
        let mut encoder = factory
            .create(&profile(CODEC_ID_H264), WINDOW)
            .expect("H.264 matches the capture codec");

        let published = encoded(true);
        slot.publish(published.clone());

        assert_eq!(
            encoder.encode(&captured()).expect("a frame is ready"),
            vec![published.clone()],
            "the encoder returns the published frame's packets"
        );
        assert_eq!(
            encoder.encode(&captured()).expect("a frame is still ready"),
            vec![published],
            "encoding clones the slot; it does not consume the frame"
        );
    }

    #[test]
    fn an_empty_slot_fails_the_encode() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, commands);
        let mut encoder = factory
            .create(&profile(CODEC_ID_H264), WINDOW)
            .expect("H.264 matches the capture codec");

        assert!(
            matches!(encoder.encode(&captured()), Err(EncodeError::Failed { .. })),
            "no published frame is an encode failure, not a duplicate of the last one"
        );
    }

    #[test]
    fn a_cleared_slot_fails_the_encode() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, commands);
        let slot = factory
            .slot(WINDOW)
            .expect("the factory captures this window");
        let mut encoder = factory
            .create(&profile(CODEC_ID_H264), WINDOW)
            .expect("H.264 matches the capture codec");

        slot.publish(encoded(true));
        slot.clear();

        assert!(
            matches!(encoder.encode(&captured()), Err(EncodeError::Failed { .. })),
            "a cleared slot repeats nothing"
        );
    }

    #[test]
    fn a_profile_with_the_wrong_codec_is_refused() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, commands);

        let refused = factory.create(&profile(CODEC_ID_H265), WINDOW);

        assert!(
            matches!(refused, Err(EncodeError::Refused { .. })),
            "an H.265 profile cannot be attached to H.264 capture bytes"
        );
    }

    #[test]
    fn a_pyrowave_profile_is_refused_until_v4_pyrowave_exists() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, commands);

        match factory.create(&profile(CODEC_ID_PYROWAVE), WINDOW) {
            Err(EncodeError::Refused { reason }) => {
                assert!(
                    reason.to_lowercase().contains("pyrowave"),
                    "the refusal names PyroWave, not a generic codec mismatch: {reason}"
                );
            }
            Err(other) => panic!("a PyroWave profile is refused, but not as a refusal: {other:?}"),
            Ok(_) => panic!("a PyroWave profile must be refused, but an encoder was created"),
        }

        let (commands, _seen) = RecordingCommands::new();
        let mut pyro_capture = PreEncodedFactory::new(WINDOW, CODEC_ID_PYROWAVE, commands);
        assert!(
            pyro_capture
                .create(&profile(CODEC_ID_PYROWAVE), WINDOW)
                .is_err(),
            "even a matching PyroWave profile is refused: there is no v4 PyroWave framing"
        );
        assert!(
            pyro_capture
                .create(&profile(CODEC_ID_H264), WINDOW)
                .is_err(),
            "PyroWave capture bytes are not H.264 bytes"
        );
    }

    #[test]
    fn a_bitrate_change_reaches_only_the_command_sink() {
        let (commands, seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, commands);
        let slot = factory
            .slot(WINDOW)
            .expect("the factory captures this window");
        let published = encoded(false);
        slot.publish(published.clone());
        let mut encoder = factory
            .create(&profile(CODEC_ID_H264), WINDOW)
            .expect("H.264 matches the capture codec");

        encoder.set_bitrate_kbps(4_500).expect("the sink takes it");

        assert_eq!(
            *seen.lock().expect("unpoisoned"),
            vec![Command::Bitrate(4_500)],
            "one bitrate command reaches the layer"
        );
        assert_eq!(
            encoder.encode(&captured()).expect("a frame is ready"),
            vec![published],
            "a bitrate change never mutates the encoded frame"
        );
    }

    #[test]
    fn a_keyframe_request_reaches_only_the_command_sink() {
        let (commands, seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, commands);
        let slot = factory
            .slot(WINDOW)
            .expect("the factory captures this window");
        let published = encoded(true);
        slot.publish(published.clone());
        let mut encoder = factory
            .create(&profile(CODEC_ID_H264), WINDOW)
            .expect("H.264 matches the capture codec");

        encoder.request_keyframe().expect("the sink takes it");

        assert_eq!(
            *seen.lock().expect("unpoisoned"),
            vec![Command::Keyframe],
            "one keyframe command reaches the layer"
        );
        assert_eq!(
            encoder.encode(&captured()).expect("a frame is ready"),
            vec![published],
            "a keyframe request never rewrites the frame"
        );
    }

    #[test]
    fn a_window_the_factory_does_not_capture_is_refused() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, commands);

        assert!(factory.slot(WINDOW + 1).is_none());
        assert!(
            matches!(
                factory.create(&profile(CODEC_ID_H264), WINDOW + 1),
                Err(EncodeError::Refused { .. })
            ),
            "there is no slot for a window the capture loop never publishes"
        );
    }
}
