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
//! where a message starts and ends. [`window_ipc`] is the one wire beside it
//! that is not an `Envelope`: the compositor's window catalog and exported
//! buffers travel over a Unix `SOCK_SEQPACKET` socket with `SCM_RIGHTS`
//! descriptors, so that wire has its own 16-byte header and reuses this
//! module's [`WindowInfo`](control::WindowInfo) record rather than the
//! envelope.

pub mod audio;
pub mod clock;
pub mod codec;
pub mod control;
pub mod errors;
pub mod fec;
pub mod ids;
pub mod input;
pub mod layer_ipc;
pub mod media;
pub mod report;
pub mod window_ipc;
pub mod wire;

pub use ids::{ClientId, SessionId, StreamId, WIRE_VERSION, WindowId};
pub use layer_ipc::{
    LAYER_IPC_HEADER_LEN, LAYER_IPC_MAGIC, LAYER_SOCKET_FILE, LAYER_STATE_ADDED,
    LAYER_STATE_REMOVED, LayerMessage, LayerSurfaceKey, LayerSurfaceKind, decode_layer_message,
    default_socket_path, encode_layer_message,
};

/// The ALPN of a v4 connection.
///
/// One connection carries the reliable control stream and the media datagrams
/// for a session, so there is one ALPN and it is declared here, once. A break
/// in the wire is a new ALPN; the client and host both name this constant
/// rather than repeating the bytes.
pub const ALPN_V4: &[u8] = b"/nestri/v4/1";
pub use wire::{
    CONTROL_FRAME_PREFIX_LEN, ENVELOPE_HEADER_LEN, Envelope, FLAG_REQUEST, FLAG_RESPONSE,
    FeatureSet, KNOWN_FEATURES, MAX_CONTROL_BODY, MAX_CONTROL_FRAME_LEN, TAG_REQUIRED_FEATURES,
    Tlv, check_required_features, check_required_features_against, check_required_features_for,
    control_frame_len, decode_control_frame, decode_envelope, decode_envelope_prefix,
    encode_control_frame, encode_envelope, find_tlv, missing_features, put_tlv, read_tlvs,
    validate_tlvs,
};

pub use window_ipc::{
    BufferFrame, BufferPlane, KIND_BUFFER_ACK, KIND_BUFFER_CANCEL, KIND_BUFFER_FRAME,
    KIND_BUFFER_REQUEST, KIND_CHANGED, KIND_CLOSED, KIND_OPENED, KIND_PRIMARY, MAX_WINDOW_IPC,
    MAX_WINDOW_IPC_BODY, MAX_WINDOW_IPC_FDS, MAX_WINDOW_IPC_PLANES, WINDOW_IPC_HEADER_LEN,
    WINDOW_IPC_MAGIC, WINDOW_IPC_VERSION, WindowIpc, WindowIpcError, decode_window_ipc,
    encode_window_ipc, recv_window_ipc, send_window_ipc,
};

use self::audio::AudioError;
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

    /// Fewer bytes than the control stream's length prefix.
    #[error("control frame prefix is {got} bytes, shorter than the {need}-byte prefix")]
    TruncatedControlFramePrefix { need: usize, got: usize },

    /// A control frame that names no envelope at all.
    #[error("control frame is {len} bytes; it must hold at least the {need}-byte envelope header")]
    EmptyControlFrame { len: usize, need: usize },

    /// A control frame past the ceiling. Checked before allocating or waiting
    /// for bytes a sender could use to make the receiver reserve gigabytes.
    #[error("control frame of {len} bytes is over the {max}-byte limit")]
    ControlFrameTooLarge { len: usize, max: usize },

    /// The frame prefix named more bytes than arrived.
    #[error("control frame declares {len} bytes but only {got} are present")]
    TruncatedControlFrame { len: usize, got: usize },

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

    /// Fewer bytes than the fixed part of a media header.
    #[error("media header is {got} bytes, shorter than the {need}-byte fixed header")]
    TruncatedMediaHeader { need: usize, got: usize },

    /// A media header version this build does not speak. Media datagrams have
    /// no handshake of their own, so the version byte is the whole negotiation:
    /// reading a layout this build does not know would misplace every field.
    #[error("media header version {version} is not the {expected} this build speaks")]
    BadMediaVersion { version: u8, expected: u8 },

    /// A media kind byte the wire does not define.
    #[error("media kind {kind} is not a kind this wire defines")]
    UnknownMediaKind { kind: u8 },

    /// A stream descriptor kind byte this build does not know. Refused rather
    /// than mapped onto video or audio: guessing which fields follow is how a
    /// descriptor decodes into something nobody sent.
    #[error("stream descriptor kind {kind} is not one this build knows")]
    UnknownDescriptorKind { kind: u8 },

    /// Stream id 0 names no stream.
    #[error("stream id 0 is not a stream")]
    ZeroStreamId,

    /// Window id 0 names no window.
    ///
    /// The catalog never mints 0, and a subscription to it would address
    /// nothing, so a message that carries it is refused rather than silently
    /// attached to no window.
    #[error("window id 0 is not a window")]
    ZeroWindowId,

    /// A required control-message field did not arrive.
    #[error("control message is missing the {field} field")]
    MissingControlField { field: &'static str },

    /// A fixed-width control-message field arrived with the wrong width.
    #[error("control message {field} is {len} bytes; expected {expected}")]
    BadControlFieldLength {
        field: &'static str,
        len: usize,
        expected: usize,
    },

    /// A control field carried a value this build does not define.
    ///
    /// Used for flags (0 or 1 only) and masks whose reserved bits are not free
    /// for a sender to set. Reading such a value as one of the defined states
    /// would invent a meaning the sender did not have.
    #[error("control message {field} is {value:#x}, which is not a value this field defines")]
    BadControlField { field: &'static str, value: u64 },

    /// A control text field is not UTF-8.
    ///
    /// Titles and error messages are text on the wire. Replacing invalid bytes
    /// would show the user a title nobody sent, so the message is refused.
    #[error("control message {field} is not valid UTF-8")]
    BadControlText { field: &'static str },

    /// A client profile field that names no picture.
    #[error("client profile {field} is zero")]
    ZeroProfileField { field: &'static str },

    /// A nested control value is longer than one TLV can carry.
    #[error("nested control value {field} is {len} bytes; a TLV value holds at most {max}")]
    ControlValueTooLong {
        field: &'static str,
        len: usize,
        max: usize,
    },

    /// A stream assignment's descriptor names a different stream.
    ///
    /// The assignment names the stream the client should expect; the descriptor
    /// names the stream the host will send. If they disagree, one of the two is
    /// wrong and the client cannot tell which.
    #[error("stream assignment names stream {stream} but its descriptor names {descriptor}")]
    StreamAssignmentMismatch { stream: u16, descriptor: u16 },

    /// A stream assignment's video descriptor names a different window.
    ///
    /// The assignment says which window the subscription is for; the descriptor
    /// says which window the packets show. A client that accepted both would
    /// not know what it is displaying.
    #[error("stream assignment names window {window} but its descriptor names {descriptor}")]
    StreamAssignmentWindowMismatch { window: u64, descriptor: u64 },

    /// A packet index at or past the frame's packet count. The last index is
    /// `count - 1`, so a count of zero refuses every index.
    #[error("packet index {index} is not below the frame's packet count {count}")]
    PacketIndexPastCount { index: u16, count: u16 },

    /// A FEC group index at or past the frame's group count. A packet that
    /// names no group of its own cannot be placed in the frame.
    #[error("FEC group index {index} is not below the frame's group count {count}")]
    FecGroupIndexPastCount { index: u8, count: u8 },

    /// A stream descriptor's FEC field named a frame's group split.
    ///
    /// A descriptor carries the negotiated ceiling — the largest `data_packets`
    /// and `repair_packets` a frame may use — not one frame's split. The
    /// `group_count`/`group_index` pair is per frame and travels in each
    /// packet's FEC extension, so in a descriptor it can only be one group at
    /// index zero. A sender that wrote anything else believes the descriptor
    /// says something it cannot, and a receiver that normalized it would act on
    /// a split nobody announced.
    #[error(
        "stream descriptor FEC field names group {index} of {count}; a descriptor announces a ceiling, not a split, so it must be group 0 of 1"
    )]
    DescriptorFecGroupSplit { index: u8, count: u8 },

    /// A FEC group wider than the 256 shards GF(2^8) can address.
    #[error("FEC group of {data} data + {repair} repair packets exceeds the 256-shard limit")]
    FecGroupTooLarge { data: u16, repair: u16 },

    /// A packet marked as both a data packet and a repair packet. The two roles
    /// are disjoint, and a receiver that had to pick one would mis-place the
    /// packet in its FEC group.
    #[error("media flags {flags:#04x} mark a packet both data and repair")]
    ConflictingFecFlags { flags: u8 },

    /// The extension area's declared length reaches past the datagram.
    #[error("media extension declares {len} bytes but only {got} remain after the header")]
    TruncatedMediaExtension { len: usize, got: usize },

    /// The per-frame FEC extension is not the fixed twelve-byte value.
    #[error("FEC extension is {len} bytes; the value is {expected}")]
    BadFecExtensionLength { len: usize, expected: usize },

    /// A media field that names nothing was zero.
    #[error("media {field} is zero")]
    ZeroMediaField { field: &'static str },

    /// A reserved field carried something other than zero. Reserved fields are
    /// the wire's promise that a future version can define them: a value this
    /// build would have to ignore is not a value a sender may set.
    #[error("media {field} is reserved and must be zero, but is {value}")]
    ReservedMediaField { field: &'static str, value: u64 },

    /// A required stream-descriptor field did not arrive.
    #[error("stream descriptor is missing the {field} field")]
    MissingDescriptorField { field: &'static str },

    /// A fixed-width stream-descriptor field arrived with the wrong width.
    #[error("stream descriptor {field} is {len} bytes; expected {expected}")]
    BadDescriptorFieldLength {
        field: &'static str,
        len: usize,
        expected: usize,
    },

    /// A receiver report with no samples. A report is evidence, and one with
    /// no measurements is not evidence of anything; acting on it would be
    /// acting on nothing.
    #[error("a receiver report must carry at least one stream sample")]
    EmptyReceiverReport,

    /// A required receiver-report field did not arrive.
    #[error("receiver report is missing the {field} field")]
    MissingReportField { field: &'static str },

    /// A fixed-width receiver-report field arrived with the wrong width.
    #[error("receiver report {field} is {len} bytes; expected {expected}")]
    BadReportFieldLength {
        field: &'static str,
        len: usize,
        expected: usize,
    },

    /// A clock probe that is not the fixed 40-byte value. A probe is four
    /// timestamps and a nonce with no length field of its own: a short one is
    /// a different message, not a probe with fewer timestamps.
    #[error("clock probe is {len} bytes; the value is {expected}")]
    BadClockProbeLength { len: usize, expected: usize },

    /// A nested audio descriptor body is longer than one TLV can carry.
    #[error("nested audio descriptor is {len} bytes; a TLV value holds at most {max}")]
    DescriptorTooLong { len: usize, max: usize },

    /// The nested audio descriptor was refused. The audio reader's own error is
    /// kept, boxed so the two error types can name each other without either
    /// being infinitely sized, and callers can still match the precise reason.
    #[error("nested audio descriptor refused: {0}")]
    AudioDescriptor(Box<AudioError>),
}

impl From<audio::AudioError> for WireError {
    fn from(error: audio::AudioError) -> Self {
        // Boxed: `AudioError` already carries a `WireError`, so naming it by
        // value here would make the two types infinitely sized.
        Self::AudioDescriptor(Box::new(error))
    }
}
