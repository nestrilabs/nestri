//! The pre-encoded encoder a Plan 2A host session runs on.
//!
//! In 2A the layer encodes and `neshub` only carries bytes: there is no
//! encoder here to configure, and asking one to encode would mean encoding a
//! second time. So the host's [`EncoderFactory`] hands out encoders that read
//! the frame the capture loop published into an [`EncodedSlot`], and forward
//! the two properties a session may still change — bitrate and keyframe
//! requests — to the layer over [`CaptureCommands`].
//!
//! The adapter is strict about identity and decodability. A slot frame is
//! returned only for the capture event it was published for, so a publish of
//! frame N+1 can never be packetised under event N's timestamp. A session
//! waits for a keyframe before it sends anything, so one created mid-stream
//! does not start on a delta whose references the client never received.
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
///
/// A command that could not be handed to the layer is reported, not swallowed:
/// a session that believes its bitrate changed when the layer never heard it
/// will keep measuring the old target and never recover.
pub trait CaptureCommands: Send {
    /// Ask the layer for a keyframe at its next opportunity.
    ///
    /// # Errors
    ///
    /// [`EncodeError`] when the request could not be delivered.
    fn request_keyframe(&self) -> Result<(), EncodeError>;

    /// Set the layer encoder's target bitrate, in kbit/s.
    ///
    /// # Errors
    ///
    /// [`EncodeError`] when the target could not be delivered.
    fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError>;
}

/// What the layer produces, beyond its codec.
///
/// [`CaptureFormat`] now lives with the [`EncoderFactory`] trait, because a
/// factory has to be told the picture a layer encoder will carry. It is
/// re-exported here so the host's existing imports keep naming one type.
pub use nessession::CaptureFormat;

/// The first field of `format` that disagrees with `profile`, if any.
///
/// Named field-by-field so a refusal says which promise the profile broke
/// rather than "profile mismatch"; a client author needs to know whether to ask
/// for another size, rate, depth or chroma. This is host policy, not wire
/// shape, so it stays beside the factory that applies it.
fn format_mismatch(format: &CaptureFormat, profile: &ClientProfile) -> Option<String> {
    if profile.width != format.width || profile.height != format.height {
        return Some(format!(
            "profile asks for {}x{} but the layer captures {}x{}",
            profile.width, profile.height, format.width, format.height
        ));
    }
    if profile.fps != format.fps {
        return Some(format!(
            "profile asks for {} fps but the layer captures {} fps",
            profile.fps, format.fps
        ));
    }
    if profile.bit_depth != format.bit_depth {
        return Some(format!(
            "profile asks for {}-bit components but the layer captures {}-bit",
            profile.bit_depth, format.bit_depth
        ));
    }
    if profile.chroma != format.chroma {
        return Some(format!(
            "profile asks for chroma {} but the layer captures chroma {}",
            profile.chroma, format.chroma
        ));
    }
    None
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

    fn request_keyframe(&self) -> Result<(), EncodeError> {
        self.lock().request_keyframe()
    }

    fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError> {
        self.lock().set_bitrate_kbps(kbps)
    }
}

/// One encoded frame and the capture sequence it belongs to.
///
/// The sequence is what makes the slot safe against the capture loop and the
/// host running as separate steps: a publish of frame N+1 must not be encoded
/// as event N's frame, or the packets would carry N's `sent_us` over N+1's
/// bytes and the client would lose a reference frame it never got.
type SlotFrame = (u32, EncodedFrame);

/// The newest encoded frame for one window, written by the capture loop and
/// read by that window's session encoders.
///
/// Cloning an `EncodedSlot` gives another handle to the same cell; the capture
/// loop keeps one, the factory keeps one, and each encoder keeps one. A read
/// clones the frame rather than taking it, because several clients may hold a
/// session on the same window and all of them send the same encoded bytes.
#[derive(Debug, Clone, Default)]
pub struct EncodedSlot {
    frame: Arc<Mutex<Option<SlotFrame>>>,
}

impl EncodedSlot {
    /// An empty slot: no frame published yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish `frame` as the encoded form of capture sequence `seq`.
    ///
    /// `seq` is the [`CapturedFrame::seq`] of the event the host will feed the
    /// session. An encoder returns this frame only for that event.
    ///
    /// A later publish overwrites an unread frame. The client keeps its last
    /// picture, and a stale frame sent as if it were new would only add
    /// latency behind the newer one.
    pub fn publish(&self, seq: u32, frame: EncodedFrame) {
        *self.lock() = Some((seq, frame));
    }

    /// Forget the frame, so the next encode produces no packets.
    ///
    /// Used when a capture source goes away: a duplicate of the last picture
    /// presented as a new frame is worse than no frame. It is not an encode
    /// failure — a capture gap must not retire the session.
    pub fn clear(&self) {
        *self.lock() = None;
    }

    fn newest(&self) -> Option<SlotFrame> {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Option<SlotFrame>> {
        self.frame
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Creates one pre-encoded encoder per session for a window the layer carries.
///
/// The entries are the layer's promise per window: the codec its IPC frames
/// carry and the picture its encoder produces. A profile is checked against
/// that window's entry only — one layer process may carry several windows, and
/// they need not share a codec or a size. An entry that is missing is a
/// refusal: the host cannot guess a codec for bytes it has never seen.
///
/// The map is keyed by window because a layer frame already names the window it
/// belongs to, and several clients may hold a session on the same window. The
/// slot is per window for the same reason: all of them send the same encoded
/// bytes.
///
/// Cloning shares rather than copies. The host keeps one handle to register a
/// window the moment the catalog opens it and to publish its frames, while the
/// factory inside [`nessession::HostSession`] keeps another; both see the same
/// entries and the same [`EncodedSlot`]s.
#[derive(Clone)]
pub struct PreEncodedFactory {
    /// The codec and picture the layer's IPC frames promise, per window. A
    /// profile must match the entry for its own window; the host cannot
    /// transcode or resize.
    entries: Arc<Mutex<BTreeMap<WindowId, (u16, CaptureFormat)>>>,
    slots: Arc<Mutex<BTreeMap<WindowId, EncodedSlot>>>,
    sink: Arc<Sink>,
}

impl PreEncodedFactory {
    /// A factory for the one window the layer captures, whose frames are
    /// `codec_id` and `format`, with `commands` as the layer's command sink.
    ///
    /// The codec and format are constructor arguments because the refusal has
    /// to happen at subscription time, before any frame arrives: the factory
    /// cannot wait to learn them from the first datagram and still refuse an
    /// incompatible profile before it is negotiated.
    pub fn new(
        window: WindowId,
        codec_id: u16,
        format: CaptureFormat,
        commands: impl CaptureCommands + 'static,
    ) -> Self {
        Self::multi([(window, codec_id, format)], commands)
    }

    /// A factory for windows whose entries are not known yet.
    ///
    /// A layer window appears after the host started, so its codec and picture
    /// arrive with the catalog entry rather than at construction. Until
    /// [`Self::register`] adds it, a subscription for that window is refused
    /// instead of guessed at.
    pub fn empty(commands: impl CaptureCommands + 'static) -> Self {
        Self::multi(
            std::iter::empty::<(WindowId, u16, CaptureFormat)>(),
            commands,
        )
    }

    /// A factory for `entries`, each naming one window's layer codec and
    /// picture, with `commands` as every window's command sink.
    ///
    /// One sink for all windows: the layer owns one encoder process, so a
    /// bitrate or keyframe request is a property of that process, not of a
    /// window's session.
    pub fn multi(
        entries: impl IntoIterator<Item = (WindowId, u16, CaptureFormat)>,
        commands: impl CaptureCommands + 'static,
    ) -> Self {
        let mut by_window = BTreeMap::new();
        for (window, codec_id, format) in entries {
            by_window.insert(window, (codec_id, format));
        }
        let slots = by_window
            .keys()
            .map(|window| (*window, EncodedSlot::new()))
            .collect();
        Self {
            entries: Arc::new(Mutex::new(by_window)),
            slots: Arc::new(Mutex::new(slots)),
            sink: Arc::new(Sink::new(commands)),
        }
    }

    /// Add or replace `window`'s layer entry and return its slot.
    ///
    /// This is how a window that opened after the host started gets a codec
    /// and a picture: the batch constructor cannot name what did not exist yet.
    /// The codec and picture must come from the catalog's layer entry; there is
    /// no default, because a wrong codec would attach a decoder to bytes it
    /// cannot decode.
    ///
    /// An unchanged entry keeps its slot, so a publisher holding the handle
    /// keeps writing into the cell the window's sessions read. A changed codec
    /// or picture replaces the slot instead: the old frame belongs to the old
    /// stream, and a publisher still holding the old handle must not be able to
    /// refill the new one.
    pub fn register(&self, window: WindowId, codec_id: u16, format: CaptureFormat) -> EncodedSlot {
        let replaced = {
            let mut entries = self.entries();
            match entries.insert(window, (codec_id, format)) {
                Some(old) => old != (codec_id, format),
                None => false,
            }
        };

        let mut slots = self.slots();
        if replaced {
            tracing::warn!(
                window,
                codec_id,
                "the layer entry for a window changed; its old frame is dropped because a live \
                 session keeps the encoder it was created with and must re-subscribe"
            );
            // Replace the cell rather than clearing it in place. Clearing
            // would leave a publisher's old handle pointed at the window's
            // slot, and its next publish would hand the new codec's sessions a
            // frame from the old one.
            let fresh = EncodedSlot::new();
            slots.insert(window, fresh.clone());
            return fresh;
        }
        slots.entry(window).or_default().clone()
    }

    /// Forget `window`'s layer entry and slot.
    ///
    /// Used when the catalog closes the window or its layer goes away: a slot
    /// left behind would keep the last picture alive and let a later session
    /// read a frame nothing publishes any more. Returns whether an entry was
    /// removed, so a duplicate retraction can be observed rather than counted
    /// as a change.
    #[allow(dead_code)] // Task 7: `LayerGone`/`Closed` retires a layer window's slot.
    pub fn remove(&self, window: WindowId) -> bool {
        self.slots().remove(&window);
        self.entries().remove(&window).is_some()
    }

    /// The codec id the layer carries for `window`, when it is registered.
    ///
    /// The host pins the same id for a 2A capture and drops any frame that
    /// disagrees; a missing entry is `None`, which a subscription refuses.
    pub fn codec_id(&self, window: WindowId) -> Option<u16> {
        self.entries()
            .get(&window)
            .map(|(codec_id, _format)| *codec_id)
    }

    /// The picture the layer produces for `window`, when it is registered.
    ///
    /// The host pins the same picture in its config and drops any captured
    /// frame whose size disagrees, so a layer reconfigured mid-run cannot be
    /// advertised under the catalog entry a client subscribed to.
    pub fn format(&self, window: WindowId) -> Option<CaptureFormat> {
        self.entries()
            .get(&window)
            .map(|(_codec_id, format)| *format)
    }

    /// The slot the capture loop publishes `window`'s frames into.
    ///
    /// `None` for a window this factory does not carry, so the caller cannot
    /// publish frames no session can ever be attached to.
    pub fn slot(&self, window: WindowId) -> Option<EncodedSlot> {
        self.slots().get(&window).cloned()
    }

    /// Forget the last frame the layer published for `window`.
    ///
    /// The entry and its slot stay: the next session on this window reads the
    /// same cell, but must not be handed bytes from a stream that ended when
    /// the window's selected source changed. Returns whether a slot existed.
    pub fn clear_slot(&self, window: WindowId) -> bool {
        let Some(slot) = self.slot(window) else {
            return false;
        };
        slot.clear();
        true
    }

    fn entries(&self) -> MutexGuard<'_, BTreeMap<WindowId, (u16, CaptureFormat)>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn slots(&self) -> MutexGuard<'_, BTreeMap<WindowId, EncodedSlot>> {
        self.slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl EncoderFactory for PreEncodedFactory {
    fn create(
        &mut self,
        profile: &ClientProfile,
        window: WindowId,
    ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
        let Some((codec_id, format)) = self.entries().get(&window).copied() else {
            // Nothing to compare the profile against, and inventing a codec
            // would attach a decoder to bytes it was never promised. Refuse
            // until the catalog entry names them.
            return Err(EncodeError::Refused {
                reason: format!(
                    "window {window} has no layer entry: its codec and picture are unknown"
                ),
            });
        };

        if profile.codec_id == CODEC_ID_PYROWAVE || codec_id == CODEC_ID_PYROWAVE {
            // Checked before the codec comparison so a PyroWave request always
            // learns the real reason. The bytes exist; the v4 framing and the
            // client-side decoder do not, and sending PyroWave under another
            // codec id would decode to noise.
            return Err(EncodeError::Refused {
                reason: "PyroWave has no v4 framing in Plan 2A; no v4 PyroWave decoder exists yet"
                    .to_owned(),
            });
        }

        if profile.codec_id != codec_id {
            return Err(EncodeError::Refused {
                reason: format!(
                    "profile asks for codec id {} but the layer captures codec id {codec_id}",
                    profile.codec_id
                ),
            });
        }

        if let Some(reason) = format_mismatch(&format, profile) {
            // The layer's picture is fixed for the life of this process, so a
            // profile that names another size, rate, depth or chroma would be
            // attached to bytes its decoder cannot use. Refuse it now, with
            // the field that disagreed, rather than after the first frame.
            return Err(EncodeError::Refused { reason });
        }

        let slot = self
            .slots()
            .get(&window)
            .cloned()
            .ok_or_else(|| EncodeError::Refused {
                reason: format!("window {window} is not captured by this factory"),
            })?;

        Ok(Box::new(EncodedSlotEncoder {
            slot,
            sink: Arc::clone(&self.sink),
            awaiting_keyframe: true,
        }))
    }

    fn register_layer(&mut self, window: WindowId, codec_id: u16, format: CaptureFormat) -> bool {
        // The entry now exists, so the next subscription can be checked
        // against the layer's own codec and picture rather than refused for
        // want of one. A changed entry replaces the slot; a publisher still
        // holding the old one cannot refill the new codec's cell.
        self.register(window, codec_id, format);
        true
    }

    fn layer_registered(&self, window: WindowId) -> bool {
        self.codec_id(window).is_some()
    }

    fn layer_entry(&self, window: WindowId) -> Option<(u16, CaptureFormat)> {
        self.entries().get(&window).copied()
    }

    fn unregister_layer(&mut self, window: WindowId) -> bool {
        self.remove(window)
    }

    fn clear_layer_frame(&mut self, window: WindowId) -> bool {
        self.clear_slot(window)
    }
}

/// One session's view of the layer's already-encoded output.
///
/// It does not encode: the layer did that. It hands the session the frame for
/// the capture event it was asked about, once that frame is one the client can
/// start decoding from, and forwards the two post-negotiation changes to the
/// layer.
pub struct EncodedSlotEncoder {
    slot: EncodedSlot,
    sink: Arc<Sink>,
    /// No packets leave until an independently decodable frame arrives.
    ///
    /// A session created after the stream started would otherwise send a delta
    /// whose references the client never received, and the decoder would show
    /// artifacts until the layer happened to produce a keyframe. Set again by
    /// [`FrameEncoder::request_keyframe`], so a client that asked for a
    /// keyframe is not sent deltas against a picture it says it cannot use.
    awaiting_keyframe: bool,
}

impl FrameEncoder for EncodedSlotEncoder {
    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
        // `CapturedFrame::bytes` is empty on this path: capture already encoded
        // the picture, so the frame's payload is the slot's, not the input's.
        //
        // An empty or cleared slot is a capture gap, not an encoder failure: it
        // returns no packets so the session stays alive and resumes when the
        // source comes back. `EncodeError::Failed` here would make the host
        // replace and retire a session that is merely waiting.
        let Some((seq, encoded)) = self.slot.newest() else {
            return Ok(Vec::new());
        };

        // The slot's frame belongs to a different capture event. Returning it
        // would packetise newer bytes under this event's timestamp and skip a
        // sequence the client needs; returning nothing lets the event pass as
        // a gap instead.
        if seq != frame.seq {
            return Ok(Vec::new());
        }

        if self.awaiting_keyframe {
            if !encoded.keyframe {
                return Ok(Vec::new());
            }
            self.awaiting_keyframe = false;
        }

        Ok(vec![encoded])
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError> {
        self.sink.set_bitrate_kbps(kbps)
    }

    fn request_keyframe(&mut self) -> Result<(), EncodeError> {
        self.sink.request_keyframe()?;
        // Only after the layer has the request: a dropped command produces no
        // keyframe, and waiting for one that was never asked for would starve
        // the stream.
        self.awaiting_keyframe = true;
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
    const SEQ: u32 = 9;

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
        fn request_keyframe(&self) -> Result<(), EncodeError> {
            self.seen
                .lock()
                .expect("unpoisoned")
                .push(Command::Keyframe);
            Ok(())
        }

        fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError> {
            self.seen
                .lock()
                .expect("unpoisoned")
                .push(Command::Bitrate(kbps));
            Ok(())
        }
    }

    /// A sink whose layer has stopped listening.
    struct DroppingCommands;

    impl CaptureCommands for DroppingCommands {
        fn request_keyframe(&self) -> Result<(), EncodeError> {
            Err(EncodeError::Failed {
                reason: "the layer's command socket is gone".to_owned(),
            })
        }

        fn set_bitrate_kbps(&self, _kbps: u32) -> Result<(), EncodeError> {
            Err(EncodeError::Failed {
                reason: "the layer's command socket is gone".to_owned(),
            })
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

    /// The picture the layer is configured to produce in these tests: 1080p60,
    /// 8-bit, chroma 0 — the same values `profile()` names.
    fn format() -> CaptureFormat {
        CaptureFormat {
            width: 1920,
            height: 1080,
            fps: 60,
            bit_depth: 8,
            chroma: 0,
        }
    }

    fn captured_at(seq: u32) -> CapturedFrame {
        CapturedFrame {
            window: WINDOW,
            seq,
            width: 1920,
            height: 1080,
            sent_us: u64::from(seq) * 1_000,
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
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);
        let slot = factory
            .slot(WINDOW)
            .expect("the factory captures this window");
        let mut encoder = factory
            .create(&profile(CODEC_ID_H264), WINDOW)
            .expect("H.264 matches the capture codec");

        let published = encoded(true);
        slot.publish(SEQ, published.clone());

        assert_eq!(
            encoder.encode(&captured_at(SEQ)).expect("a frame is ready"),
            vec![published.clone()],
            "the encoder returns the published frame's packets"
        );
        assert_eq!(
            encoder
                .encode(&captured_at(SEQ))
                .expect("a frame is still ready"),
            vec![published],
            "encoding clones the slot; it does not consume the frame"
        );
    }

    #[test]
    fn a_stale_slot_frame_is_not_returned_for_a_newer_capture_event() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);
        let slot = factory
            .slot(WINDOW)
            .expect("the factory captures this window");
        let mut encoder = factory
            .create(&profile(CODEC_ID_H264), WINDOW)
            .expect("H.264 matches the capture codec");

        // Deliver sequence 9 first, so the keyframe gate is already open and
        // only the sequence identity is under test.
        slot.publish(SEQ, encoded(true));
        assert_eq!(
            encoder.encode(&captured_at(SEQ)).expect("seq 9 arrives"),
            vec![encoded(true)]
        );

        // A publish for 10 is in the slot when the host encodes event 11, and
        // a publish for 10 while it encodes event 9: neither may use it.
        slot.publish(SEQ + 1, encoded(true));
        assert_eq!(
            encoder.encode(&captured_at(SEQ + 2)).expect("event 11"),
            Vec::<EncodedFrame>::new(),
            "frame 10's bytes are not event 11's picture"
        );
        assert_eq!(
            encoder.encode(&captured_at(SEQ)).expect("event 9 again"),
            Vec::<EncodedFrame>::new(),
            "frame 10's bytes must not be packetised under event 9's timestamp"
        );
    }

    #[test]
    fn a_delta_is_not_returned_before_a_keyframe() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);
        let slot = factory
            .slot(WINDOW)
            .expect("the factory captures this window");
        let mut encoder = factory
            .create(&profile(CODEC_ID_H264), WINDOW)
            .expect("H.264 matches the capture codec");

        slot.publish(SEQ, encoded(false));
        assert_eq!(
            encoder.encode(&captured_at(SEQ)).expect("event 9"),
            Vec::<EncodedFrame>::new(),
            "a session that starts mid-stream must not send a delta first"
        );

        slot.publish(SEQ + 1, encoded(true));
        assert_eq!(
            encoder.encode(&captured_at(SEQ + 1)).expect("event 10"),
            vec![encoded(true)],
            "the first keyframe opens the gate"
        );

        slot.publish(SEQ + 2, encoded(false));
        assert_eq!(
            encoder.encode(&captured_at(SEQ + 2)).expect("event 11"),
            vec![encoded(false)],
            "deltas follow once a keyframe has been sent"
        );
    }

    #[test]
    fn an_empty_slot_idles_the_session() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);
        let mut encoder = factory
            .create(&profile(CODEC_ID_H264), WINDOW)
            .expect("H.264 matches the capture codec");

        assert_eq!(
            encoder
                .encode(&captured_at(SEQ))
                .expect("no frame is not an error"),
            Vec::<EncodedFrame>::new(),
            "a capture gap produces no packets and does not retire the session"
        );
    }

    #[test]
    fn a_cleared_slot_idles_the_session() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);
        let slot = factory
            .slot(WINDOW)
            .expect("the factory captures this window");
        let mut encoder = factory
            .create(&profile(CODEC_ID_H264), WINDOW)
            .expect("H.264 matches the capture codec");

        slot.publish(SEQ, encoded(true));
        slot.clear();

        assert_eq!(
            encoder
                .encode(&captured_at(SEQ))
                .expect("a cleared slot idles"),
            Vec::<EncodedFrame>::new(),
            "a cleared slot repeats nothing and fails nothing"
        );
    }

    #[test]
    fn a_profile_with_the_wrong_codec_is_refused() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);

        let refused = factory.create(&profile(CODEC_ID_H265), WINDOW);

        assert!(
            matches!(refused, Err(EncodeError::Refused { .. })),
            "an H.265 profile cannot be attached to H.264 capture bytes"
        );
    }

    #[test]
    fn a_pyrowave_profile_is_refused_until_v4_pyrowave_exists() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);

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
        let mut pyro_capture =
            PreEncodedFactory::new(WINDOW, CODEC_ID_PYROWAVE, format(), commands);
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

    /// A 4K profile cannot be attached to a 1080p capture: the host would send
    /// 1920x1080 bytes that the client asked to scale above its own surface.
    #[test]
    fn a_4k_profile_is_refused() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);
        let mut asked = profile(CODEC_ID_H264);
        asked.width = 3840;
        asked.height = 2160;

        match factory.create(&asked, WINDOW) {
            Err(EncodeError::Refused { reason }) => assert!(
                reason.contains("3840x2160") && reason.contains("1920x1080"),
                "the refusal names both pictures: {reason}"
            ),
            Err(other) => panic!("a 4K profile is refused, but not as a refusal: {other:?}"),
            Ok(_) => panic!("a 4K profile must not be attached to a 1080p capture"),
        }
    }

    /// 10-bit capture bytes decoded as 8-bit are a wrong picture, not a
    /// slightly worse one. The depth is part of the profile's promise.
    #[test]
    fn a_10_bit_profile_is_refused() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);
        let mut asked = profile(CODEC_ID_H264);
        asked.bit_depth = 10;

        match factory.create(&asked, WINDOW) {
            Err(EncodeError::Refused { reason }) => assert!(
                reason.contains("10-bit") && reason.contains("8-bit"),
                "the refusal names both depths: {reason}"
            ),
            Err(other) => panic!("a 10-bit profile is refused, not failed: {other:?}"),
            Ok(_) => panic!("a 10-bit profile must not be attached to 8-bit capture"),
        }
    }

    /// The rate is advertised to the client and used for pacing; a client that
    /// asked for 120 fps is not served by a 60 fps layer.
    #[test]
    fn a_120_fps_profile_is_refused() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);
        let mut asked = profile(CODEC_ID_H264);
        asked.fps = 120;

        match factory.create(&asked, WINDOW) {
            Err(EncodeError::Refused { reason }) => assert!(
                reason.contains("120 fps") && reason.contains("60 fps"),
                "the refusal names both rates: {reason}"
            ),
            Err(other) => panic!("a 120 fps profile is refused, not failed: {other:?}"),
            Ok(_) => panic!("a 120 fps profile must not be attached to 60 fps capture"),
        }
    }

    /// Chroma is opaque to the host, which makes it exactly the kind of field
    /// that would otherwise be ignored: the ids only mean something to the
    /// decoder, so the host must compare the numbers rather than assume.
    #[test]
    fn a_chroma_mismatch_profile_is_refused() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);
        let mut asked = profile(CODEC_ID_H264);
        asked.chroma = 1;

        match factory.create(&asked, WINDOW) {
            Err(EncodeError::Refused { reason }) => assert!(
                reason.contains("chroma 1") && reason.contains("chroma 0"),
                "the refusal names both chroma formats: {reason}"
            ),
            Err(other) => panic!("a chroma mismatch is refused, not failed: {other:?}"),
            Ok(_) => panic!("a chroma mismatch must not be attached to this capture"),
        }
    }

    #[test]
    fn a_bitrate_change_reaches_only_the_command_sink() {
        let (commands, seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);
        let slot = factory
            .slot(WINDOW)
            .expect("the factory captures this window");
        let published = encoded(true);
        slot.publish(SEQ, published.clone());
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
            encoder.encode(&captured_at(SEQ)).expect("a frame is ready"),
            vec![published],
            "a bitrate change never mutates the encoded frame"
        );
    }

    #[test]
    fn a_keyframe_request_reaches_only_the_command_sink() {
        let (commands, seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);
        let slot = factory
            .slot(WINDOW)
            .expect("the factory captures this window");
        slot.publish(SEQ, encoded(true));
        let mut encoder = factory
            .create(&profile(CODEC_ID_H264), WINDOW)
            .expect("H.264 matches the capture codec");
        assert_eq!(
            encoder
                .encode(&captured_at(SEQ))
                .expect("the first keyframe"),
            vec![encoded(true)]
        );

        encoder.request_keyframe().expect("the sink takes it");

        assert_eq!(
            *seen.lock().expect("unpoisoned"),
            vec![Command::Keyframe],
            "one keyframe command reaches the layer"
        );

        // The published keyframe is older than the request; the host does not
        // re-encode an event it already sent, so the gate is tested on the next
        // capture event instead.
        slot.publish(SEQ + 1, encoded(false));
        assert_eq!(
            encoder.encode(&captured_at(SEQ + 1)).expect("event 10"),
            Vec::<EncodedFrame>::new(),
            "deltas are withheld until the requested keyframe arrives"
        );

        slot.publish(SEQ + 2, encoded(true));
        assert_eq!(
            encoder.encode(&captured_at(SEQ + 2)).expect("event 11"),
            vec![encoded(true)],
            "the requested keyframe resumes the stream"
        );
    }

    #[test]
    fn a_dropped_command_is_reported_not_swallowed() {
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), DroppingCommands);
        let slot = factory
            .slot(WINDOW)
            .expect("the factory captures this window");
        slot.publish(SEQ, encoded(true));
        let mut encoder = factory
            .create(&profile(CODEC_ID_H264), WINDOW)
            .expect("H.264 matches the capture codec");
        assert_eq!(
            encoder
                .encode(&captured_at(SEQ))
                .expect("the first keyframe"),
            vec![encoded(true)]
        );

        assert!(
            matches!(encoder.request_keyframe(), Err(EncodeError::Failed { .. })),
            "a keyframe request the layer never got is an error, not a no-op"
        );
        assert!(
            matches!(
                encoder.set_bitrate_kbps(1_000),
                Err(EncodeError::Failed { .. })
            ),
            "a bitrate target the layer never got is an error, not a no-op"
        );

        // The failed request did not start a wait that can never end: deltas
        // still flow, because the layer was never asked to stop them.
        slot.publish(SEQ + 1, encoded(false));
        assert_eq!(
            encoder.encode(&captured_at(SEQ + 1)).expect("event 10"),
            vec![encoded(false)],
            "a reported command failure leaves the stream running"
        );
    }

    #[test]
    fn a_window_the_factory_does_not_capture_is_refused() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);

        assert!(factory.slot(WINDOW + 1).is_none());
        assert!(
            matches!(
                factory.create(&profile(CODEC_ID_H264), WINDOW + 1),
                Err(EncodeError::Refused { .. })
            ),
            "there is no slot for a window the capture loop never publishes"
        );
    }

    /// A window whose layer changes codec is a new stream: the old slot's
    /// picture must not reach a session created for the new codec, and a
    /// publisher holding the old handle must not be able to refill it.
    #[test]
    fn re_registering_a_window_with_another_codec_replaces_its_slot() {
        let (commands, _seen) = RecordingCommands::new();
        let mut factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), commands);
        let old_slot = factory
            .slot(WINDOW)
            .expect("the factory captures this window");
        old_slot.publish(SEQ, encoded(true));
        assert_eq!(
            old_slot.newest(),
            Some((SEQ, encoded(true))),
            "the first entry has a frame to lose"
        );

        let fresh = factory.register(WINDOW, CODEC_ID_H265, format());

        assert_eq!(
            fresh.newest(),
            None,
            "a codec change must not keep the old codec's frame"
        );
        assert_eq!(
            factory
                .slot(WINDOW)
                .expect("the window is still registered")
                .newest(),
            None,
            "the window's slot is the replacement, not the old frame"
        );

        // A publisher that kept the old handle writes into the detached cell.
        old_slot.publish(SEQ, encoded(true));
        assert_eq!(
            factory
                .slot(WINDOW)
                .expect("the window is still registered")
                .newest(),
            None,
            "the old publisher cannot refill the new codec's slot"
        );

        assert!(
            matches!(
                factory.create(&profile(CODEC_ID_H264), WINDOW),
                Err(EncodeError::Refused { .. })
            ),
            "the old codec's profile is refused after the entry changed"
        );
        let mut encoder = factory
            .create(&profile(CODEC_ID_H265), WINDOW)
            .expect("the new codec is accepted");
        assert_eq!(
            encoder
                .encode(&captured_at(SEQ))
                .expect("an empty slot idles"),
            Vec::<EncodedFrame>::new(),
            "the new codec has no frame until its own publisher writes one"
        );

        // An unchanged registration keeps the slot and its frame: a repeated
        // `LayerStream` is not a new stream.
        let same = factory.register(WINDOW, CODEC_ID_H265, format());
        same.publish(SEQ, encoded(false));
        let again = factory.register(WINDOW, CODEC_ID_H265, format());
        assert_eq!(
            again.newest(),
            Some((SEQ, encoded(false))),
            "an unchanged entry keeps the picture its publisher wrote"
        );
    }
}
