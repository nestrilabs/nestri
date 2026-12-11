//! What an encoder accepts and what it produces.
//!
//! The traits are the whole GPU boundary. A host session never knows which
//! codec implementation is behind them; it only knows that a factory refused or
//! produced an encoder, and that an encoder refused or produced packets.

use std::sync::{Mutex, MutexGuard};

use nesprotocol::v4::control::ClientProfile;
use nesprotocol::v4::ids::WindowId;
use thiserror::Error;

/// One frame as capture handed it over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFrame {
    /// The window the frame belongs to.
    pub window: WindowId,
    /// The window's frame sequence.
    pub seq: u32,
    /// The frame's width in pixels.
    pub width: u32,
    /// The frame's height in pixels.
    pub height: u32,
    /// When capture took this frame, in microseconds.
    ///
    /// The host has no clock: this is the caller's timestamp and travels
    /// unchanged into every media header the frame produces. `packetise` never
    /// invents one.
    pub sent_us: u64,
    /// The frame's bytes in whatever layout capture produced.
    pub bytes: Vec<u8>,
}

/// One encoded frame: its packets and whether it is a keyframe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    /// The frame split into media payloads. Every element becomes one packet.
    pub data: Vec<Vec<u8>>,
    /// Whether the frame is independently decodable.
    pub keyframe: bool,
}

/// Why an encoder could not be created or could not encode.
///
/// The session layer maps this to a typed control error; it never treats a
/// failure as a reason to change another session.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodeError {
    /// The host's encoder budget is full. This is the one refusal a caller can
    /// resolve by waiting for another session to leave.
    #[error("encoder budget exhausted: {active} active sessions, limit {limit}")]
    BudgetExhausted {
        /// Sessions already holding an encoder.
        active: usize,
        /// The host's cap.
        limit: usize,
    },

    /// The implementation cannot encode this profile or window.
    #[error("encoder refused the profile: {reason}")]
    Refused {
        /// What the implementation refused.
        reason: String,
    },

    /// The encoder existed but failed while encoding.
    #[error("encoder failed: {reason}")]
    Failed {
        /// What failed.
        reason: String,
    },
}

/// What a layer's encoder produces, beyond its codec.
///
/// The v4 profile is a promise about the picture a client can decode: size,
/// rate, component depth and chroma format. The layer's IPC frame names the
/// codec, and the registry and window IPC now carry this record too — the host
/// must state what the encoder actually made rather than infer it. A profile
/// is refused when it disagrees with this value, before a session exists,
/// because the host cannot transcode, resize or drop from 10 bits to 8 — it can
/// only carry the bytes the layer made.
///
/// The type lives here because [`EncoderFactory`] is the seam that receives it:
/// a factory that can hand out a layer encoder has to be told the picture it
/// will carry. The host-side policy of comparing it with a profile stays with
/// the factory implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureFormat {
    /// Encoded picture width in pixels.
    pub width: u32,
    /// Encoded picture height in pixels.
    pub height: u32,
    /// Frames per second the layer is configured to produce.
    pub fps: u16,
    /// Bits per component the layer encodes: 8, 10 or 12.
    pub bit_depth: u8,
    /// The chroma format id the layer encodes, opaque to the host.
    pub chroma: u8,
}

/// One encoded frame and the capture sequence it belongs to.
///
/// The sequence is what makes the slot safe against the capture loop and the
/// host running as separate steps: a publish of frame N+1 must not be encoded
/// as event N's frame, or the packets would carry N's `sent_us` over N+1's
/// bytes and the client would lose a reference frame it never got.
type SlotFrame = (u32, EncodedFrame);

/// The newest encoded frame for one window, written by the capture side and
/// read by that window's session encoders.
///
/// Cloning an `EncodedSlot` gives another handle to the same cell; the capture
/// loop keeps one, the factory keeps one, and each encoder keeps one. A read
/// clones the frame rather than taking it, because several clients may hold a
/// session on the same window and all of them send the same encoded bytes.
///
/// The cell lives here, beside [`EncoderFactory`], because the factory trait
/// hands it out: the host must publish into the exact cell the session's
/// encoder reads, and two unrelated types could only be the same cell by
/// sharing this handle.
#[derive(Debug, Clone, Default)]
pub struct EncodedSlot {
    frame: std::sync::Arc<Mutex<Option<SlotFrame>>>,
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

    /// The newest frame and the capture sequence it belongs to.
    ///
    /// The read side of the cell: an encoder asks for it on every capture
    /// event and only returns the frame whose sequence matches. `None` means
    /// nothing was published, or the last frame was cleared.
    pub fn newest(&self) -> Option<SlotFrame> {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Option<SlotFrame>> {
        self.frame
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Creates one concrete encoder per encode session.
///
/// The factory is the budget's owner: it is the only place that knows whether
/// another encoder can be created.
pub trait EncoderFactory {
    /// Create an encoder for `profile` and `window`.
    ///
    /// # Errors
    ///
    /// [`EncodeError::BudgetExhausted`] when no encoder can be created, or any
    /// other refusal from the implementation.
    fn create(
        &mut self,
        profile: &ClientProfile,
        window: WindowId,
    ) -> Result<Box<dyn FrameEncoder>, EncodeError>;

    /// Whether an encoder this factory created for `window` may run on a
    /// worker.
    ///
    /// A host that installed a worker factory has stated that it can move
    /// encodes off its loop, but only the factory knows what the encoder reads.
    /// A compositor encoder reads the frame store the worker dispatch holds a
    /// reference to; a layer encoder reads the layer's own slot, and its frame
    /// was never imported into that store. Sending a layer encode to a worker
    /// would make the dispatch refuse every frame for a missing image, so the
    /// window would stream nothing.
    ///
    /// The default is `false`: a factory that has not said its encoders can
    /// outlive the host call keeps them inline, which is always safe.
    fn wants_worker(&self, window: WindowId) -> bool {
        let _ = window;
        false
    }

    /// Register that the layer in `window`'s process produces `codec_id` and
    /// `format`, so a later subscription can choose the layer path.
    ///
    /// The values come from the layer's own announcement, never from a client
    /// profile: a guessed codec would attach a decoder to bytes it cannot
    /// decode. Returns whether the factory now holds an entry for `window`; the
    /// default refuses, for a factory with no layer branch.
    fn register_layer(&mut self, window: WindowId, codec_id: u16, format: CaptureFormat) -> bool {
        let _ = (window, codec_id, format);
        false
    }

    /// Whether a layer entry for `window` has been registered.
    ///
    /// The host asks this before promising a layer session: a window the map
    /// selects for `LAYER` but no factory has an entry for has no encoder to
    /// create, and the refusal is `CAPTURE_UNAVAILABLE`, not a profile refusal.
    /// The default is `false`, matching [`Self::register_layer`]'s default.
    fn layer_registered(&self, window: WindowId) -> bool {
        let _ = window;
        false
    }

    /// The codec and picture the layer entry for `window` currently holds.
    ///
    /// The host compares an incoming `LayerStream` with this before replacing
    /// the entry: a changed picture replaces the window's slot, and a session
    /// created on the old entry would read an empty cell forever. `None` for a
    /// factory with no layer branch, or a window it has not been told about.
    fn layer_entry(&self, window: WindowId) -> Option<(u16, CaptureFormat)> {
        let _ = window;
        None
    }

    /// Drop the layer entry for `window`, because its catalog entry or its
    /// binding is gone.
    ///
    /// Returns whether an entry was removed. The default does nothing, for a
    /// factory with no layer branch.
    fn unregister_layer(&mut self, window: WindowId) -> bool {
        let _ = window;
        false
    }

    /// Forget the layer's last encoded frame for `window`, keeping the entry.
    ///
    /// Used when the window's selected source changes: bytes the layer encoded
    /// before the switch belong to a stream that is over, and a session created
    /// after the next subscription must not be handed one as if it were new.
    /// Returns whether a slot was cleared. The default does nothing, for a
    /// factory with no layer branch.
    fn clear_layer_frame(&mut self, window: WindowId) -> bool {
        let _ = window;
        false
    }

    /// The cell the layer publishes `window`'s encoded frames into.
    ///
    /// The host publishes a layer frame here and then feeds the same capture
    /// event to the sessions, so a session's encoder reads exactly the bytes
    /// the host wrote — not a copy, and not bytes under another sequence. The
    /// handle must be the one the session's encoder holds.
    ///
    /// `None` for a factory with no layer branch, or a window it has not been
    /// told about; a caller with no cell has nothing to publish into.
    fn layer_slot(&self, window: WindowId) -> Option<EncodedSlot> {
        let _ = window;
        None
    }
}

/// One concrete encoder, owned by exactly one client's session.
///
/// `Send` is part of the seam because the encoder is moved to the thread that
/// runs it: the host creates it on its own loop and hands it to an encode
/// worker. A factory's boxed return value is therefore movable too, and the
/// boxed form is itself an encoder ([`FrameEncoder`] is implemented for
/// `Box<T>`), so a worker can own exactly what `EncoderFactory::create`
/// produces.
pub trait FrameEncoder: Send {
    /// Encode one captured frame.
    ///
    /// # Errors
    ///
    /// Any refusal from the implementation.
    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError>;

    /// Change this encoder's target bitrate.
    ///
    /// This is the only property a session may change after negotiation.
    ///
    /// # Errors
    ///
    /// Any refusal from the implementation.
    fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError>;

    /// Ask this encoder for a keyframe at its next opportunity.
    ///
    /// The session calls this when a client requests one and once right after
    /// creating the session, so the first frame a client receives is
    /// independently decodable. The default does nothing, so an encoder that
    /// cannot force a keyframe still satisfies the trait; a real encoder
    /// overrides it.
    ///
    /// # Errors
    ///
    /// Any refusal from the implementation. The session maps a failure to one
    /// typed control error and never touches another session.
    fn request_keyframe(&mut self) -> Result<(), EncodeError> {
        Ok(())
    }
}

/// The boxed form a factory returns is itself an encoder.
///
/// Forwarding, rather than a second adapter type, is what lets
/// [`crate::EncoderFactory::create`]'s `Box<dyn FrameEncoder>` be handed
/// directly to anything that owns a `FrameEncoder` — in particular an encode
/// worker. The box is `Send` because the trait is, so there is nothing to
/// unwrap and no concrete type the caller must know.
impl<T: FrameEncoder + ?Sized> FrameEncoder for Box<T> {
    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
        (**self).encode(frame)
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError> {
        (**self).set_bitrate_kbps(kbps)
    }

    fn request_keyframe(&mut self) -> Result<(), EncodeError> {
        (**self).request_keyframe()
    }
}
