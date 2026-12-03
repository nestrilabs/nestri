//! What an encoder accepts and what it produces.
//!
//! The traits are the whole GPU boundary. A host session never knows which
//! codec implementation is behind them; it only knows that a factory refused or
//! produced an encoder, and that an encoder refused or produced packets.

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
}

/// One concrete encoder, owned by exactly one client's session.
pub trait FrameEncoder {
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
