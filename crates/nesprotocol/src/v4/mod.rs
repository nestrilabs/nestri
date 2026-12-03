//! The v4 wire.
//!
//! A clean break from the v2/v3 modules beside it in this crate. Those encoded
//! control messages as fixed structs read by offset, so every added field was
//! a new layout and every reader had to know which layout it had. v4 carries
//! control messages in one envelope whose body is an open TLV list: a new field
//! is a new tag, an unknown tag is skipped, and codecs and FEC schemes are IDs
//! plus opaque configuration rather than assumption baked into the framing.
//!
//! Scope here is the framing itself — IDs, [`Envelope`], [`Tlv`] — so that
//! media, FEC, audio and the session layers can be built on one definition of
//! where a message starts and ends.

pub mod audio;
pub mod fec;
pub mod ids;
pub mod wire;

pub use ids::{ClientId, SessionId, StreamId, WIRE_VERSION, WindowId};
pub use wire::{
    ENVELOPE_HEADER_LEN, Envelope, FLAG_REQUEST, FLAG_RESPONSE, FeatureSet, KNOWN_FEATURES,
    MAX_CONTROL_BODY, TAG_REQUIRED_FEATURES, Tlv, check_required_features,
    check_required_features_against, check_required_features_for, decode_envelope,
    decode_envelope_prefix, encode_envelope, find_tlv, missing_features, put_tlv, read_tlvs,
};

use thiserror::Error;

/// Why a v4 message could not be encoded or read.
///
/// One error type for the whole wire, shared by every module that grows on top
/// of it, so a caller of the session layer has one thing to match on rather
/// than one per module.
///
/// Every variant names the bytes it was unhappy about. A decoder that says only
/// "malformed" leaves the far end guessing whether it sent the wrong message or
/// the connection mangled it, and those need different fixes.
///
/// Not exhaustive: modules built on this wire (media, audio, FEC) add their own
/// refusals, and a caller outside the crate should match the cases it can act
/// on rather than the whole list.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum WireError {
    /// Fewer bytes than the fixed part of an envelope.
    #[error("message is {got} bytes, shorter than the {need}-byte envelope header")]
    TruncatedEnvelope { need: usize, got: usize },

    /// The length field named more body than arrived.
    #[error("envelope declares a {len}-byte body but only {got} bytes are present")]
    TruncatedBody { len: usize, got: usize },

    /// A control body past the ceiling. The sender has a bug; the receiver
    /// must not allocate whatever the header asked for.
    #[error("control body of {len} bytes is over the {max}-byte limit")]
    BodyTooLarge { len: usize, max: usize },

    /// More than one message in the buffer. The envelope's length frames
    /// exactly one; the caller has not split the stream.
    #[error("{extra} bytes follow the end of the envelope")]
    TrailingBytes { extra: usize },

    /// Message type 0, which the wire does not define.
    #[error("message type 0 is not a message")]
    ZeroKind,

    /// A TLV header cut short, so there is not even a tag to name.
    #[error("TLV list ends at offset {offset} with {remaining} bytes, less than a 4-byte header")]
    TlvHeaderTruncated { offset: usize, remaining: usize },

    /// A TLV whose length reaches past the end of the body.
    #[error("TLV {tag:#06x} at offset {offset} declares {len} bytes but only {remaining} remain")]
    TlvValueTruncated {
        offset: usize,
        tag: u16,
        len: usize,
        remaining: usize,
    },

    /// The peer requires features this build does not implement. Guessing what
    /// it meant is how a handshake succeeds and the picture never arrives.
    ///
    /// `kind` names the message that failed, so the caller can answer the right
    /// request rather than only reporting that something did not work.
    #[error(
        "message {kind:#06x} requires wire features this build does not implement: {unknown:#x}"
    )]
    UnsupportedRequiredFeature { kind: u16, unknown: FeatureSet },

    /// A `required_features` value that is not a full bitmask. A truncated mask
    /// would read as requiring fewer features than the sender meant.
    #[error("message {kind:#06x} has a {len}-byte required_features; expected an 8-byte bitmask")]
    BadRequiredFeatures { kind: u16, len: usize },
}
