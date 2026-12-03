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
