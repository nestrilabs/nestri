//! The compositor window IPC: catalog and buffer messages over `SOCK_SEQPACKET`.
//!
//! nescope dials out to neshub on one `SOCK_SEQPACKET` Unix socket and every
//! message is exactly one datagram. That is the same direction as the input
//! IPC, and seqpacket rather than stream for two reasons: a datagram boundary
//! means a reader never has to re-frame a stream, and `SCM_RIGHTS` descriptors
//! are delivered with — and only with — the message that named them. A stream
//! socket would separate the two by an arbitrary number of bytes.
//!
//! # Header
//!
//! ```text
//! offset  0  magic u32 LE          0x4E34_5731, "N4W1"
//! offset  4  version u16 LE        1
//! offset  6  kind u8               see KIND_*
//! offset  7  flags u8              reserved: 0
//! offset  8  body_len u32 LE       bytes after the header; exactly one datagram
//! offset 12  reserved u32 LE       must be 0
//! ```
//!
//! Sixteen bytes, no padding between fields: twelve bytes of meaning and a
//! four-byte reserved word. The reserved bytes are refused when set, not
//! ignored: a version that later defines them relies on this one having refused
//! them.
//!
//! The body carries no second copy of `kind` or `flags`. The header is the one
//! authority for what a message is; a body that repeated the discriminator
//! would create two facts that can disagree.
//!
//! # Bodies
//!
//! ```text
//! Opened / Changed    the control wire's WindowInfo record: its TLV list,
//!                     unwrapped, because body_len already frames it
//! Closed              window u64
//! Primary             window u64, or empty for "no primary hint"
//! BufferRequest       window u64
//! BufferCancel        window u64
//! BufferAck           window u64, seq u32
//! BufferFrame         window u64, seq u32, width u32, height u32, fourcc u32,
//!                     modifier u64, plane_count u16,
//!                     plane_count × (offset u32, stride u32)
//! LayerStream         window u64, pid u32, codec u16, reserved u16, width u32,
//!                     height u32, fps u16, bit_depth u8, chroma u8
//! LayerGone           window u64
//! ```
//!
//! The catalog record is the same TLV shape the control wire uses, produced and
//! read by `control.rs`'s own `WindowInfo` codec. The two wires describe the
//! same catalog, so a second set of field tags here would be a second
//! definition of `WindowInfo` that a later field could update on one side only.
//!
//! # Descriptors
//!
//! A [`WindowIpc::BufferFrame`] carries `plane_count + 1` descriptors in one
//! `SCM_RIGHTS` message: the DMA-BUF plane fds in plane order, then one
//! sync-file fd. The sync fd is not optional on the wire — the design refuses
//! an unfenced compositor frame as a source, and a frame without a fence must
//! never reach the encoder. Every other message carries none.
//!
//! Both ends check the count: the sender refuses to emit a message whose
//! descriptor list disagrees with its body, and the receiver refuses a
//! datagram whose descriptors disagree with its message. A receiver that
//! trusted only the sender's check would accept a frame from any other
//! implementation of this codec, and would then import planes it does not have.
//!
//! The receiver takes ownership of every descriptor the kernel installed
//! *before* it looks at any message or truncation flag. A refusal that returns
//! while descriptors sit installed in the process leaks them — nothing else
//! can close a descriptor number this process has never seen — so even a
//! truncated datagram's descriptors are wrapped and then closed. The kernel
//! copies as many descriptors as fit when it truncates an `SCM_RIGHTS`
//! message, which is exactly the case that must not leak.
//!
//! # Ancillary buffer
//!
//! The receive buffer is sized for the wire's maximum descriptors *plus* the
//! control messages a receiver can ask its own socket for: `SO_PASSCRED`
//! delivers `SCM_CREDENTIALS` on every datagram, and a timestamping socket
//! delivers a timestamp. A buffer sized for exactly five descriptors would
//! refuse every legitimate frame the moment credentials were enabled. Known
//! control messages are accepted and ignored; any other level or type is
//! refused explicitly rather than skipped, so a control message this build
//! does not understand cannot pass unexamined.
//!
//! # Refusals
//!
//! Bad magic, a version this build does not speak, an undefined kind, nonzero
//! reserved bytes, a body length that disagrees with the datagram (either
//! direction — a short body is not a shorter message, and trailing bytes are a
//! second message nobody framed), a body the wrong size for its kind, window id
//! 0, a frame with no planes or more than [`MAX_WINDOW_IPC_PLANES`], a frame
//! with a zero width, height or stride or a dimension past
//! [`MAX_WINDOW_IPC_DIMENSION`], and a descriptor count that is not
//! `plane_count + 1` or `0`.
//!
//! # Buffers
//!
//! [`encode_window_ipc`] refuses a message past [`MAX_WINDOW_IPC`], and
//! [`recv_window_ipc`] reads into the caller's buffer — it allocates nothing
//! but the descriptor list and one aligned ancillary buffer. A caller therefore
//! passes a `MAX_WINDOW_IPC`-byte buffer and a datagram longer than it is
//! refused with `MSG_TRUNC` rather than silently truncated.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixDatagram;

use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};
use thiserror::Error;

use super::WireError;
use super::control::{WindowInfo, check_window_id, decode_window_info, window_info_value};
use super::ids::WindowId;
use super::layer_ipc::LayerFormat;

/// `"N4W1"` little-endian: the first four bytes of every datagram.
pub const WINDOW_IPC_MAGIC: u32 = 0x4E34_5731;

/// The window IPC version this build speaks.
///
/// A break in the layout is a new version, not a new kind: an older reader must
/// refuse the whole datagram rather than read a field at the wrong offset.
pub const WINDOW_IPC_VERSION: u16 = 1;

/// The fixed header width: `magic(4) + version(2) + kind(1) + flags(1) +
/// body_len(4) + reserved(4)`.
pub const WINDOW_IPC_HEADER_LEN: usize = 16;

/// The largest datagram this wire carries: 64 KiB, header included.
///
/// A catalog record is a title and a size; a buffer frame is a few dozen bytes
/// and its descriptors travel out of band. The bound exists so a reader sizes
/// one buffer and a sender cannot make it reserve more.
pub const MAX_WINDOW_IPC: usize = 64 * 1024;

/// The largest body a datagram can hold.
pub const MAX_WINDOW_IPC_BODY: usize = MAX_WINDOW_IPC - WINDOW_IPC_HEADER_LEN;

/// The most DMA-BUF planes one frame may describe.
///
/// Four is DRM's maximum plane count for a single framebuffer, and it is what
/// bounds the ancillary buffer a receiver has to provide: an unbounded
/// `plane_count` would let a sender ask for a descriptor array this build
/// cannot size.
pub const MAX_WINDOW_IPC_PLANES: usize = 4;

/// The most descriptors one message can carry: one per plane, plus the sync fd.
pub const MAX_WINDOW_IPC_FDS: usize = MAX_WINDOW_IPC_PLANES + 1;

/// The largest width or height a frame may describe: 16 384 pixels.
///
/// This is the framebuffer bound the graphics stack reports (DRM and Vulkan
/// both stop at 2^14), so a larger value is a sender bug, not a picture. It is
/// a wire sanity bound, not a profile check: a codec's own limits are narrower
/// and belong to the encoder, not to the transport that carries the buffer.
pub const MAX_WINDOW_IPC_DIMENSION: u32 = 16_384;

// ── Kind bytes ─────────────────────────────────────────────────

/// `Opened`: a window entered the catalog.
pub const KIND_OPENED: u8 = 1;
/// `Changed`: a catalogued window's metadata changed.
pub const KIND_CHANGED: u8 = 2;
/// `Closed`: a window left the catalog.
pub const KIND_CLOSED: u8 = 3;
/// `Primary`: the primary-window hint moved or cleared.
pub const KIND_PRIMARY: u8 = 4;
/// `BufferRequest`: the host wants a window's next committed buffer.
pub const KIND_BUFFER_REQUEST: u8 = 5;
/// `BufferCancel`: the host no longer wants that window's buffers.
pub const KIND_BUFFER_CANCEL: u8 = 6;
/// `BufferFrame`: one committed buffer, with its planes and fence.
pub const KIND_BUFFER_FRAME: u8 = 7;
/// `BufferAck`: every subscribed encoder has finished reading that frame.
pub const KIND_BUFFER_ACK: u8 = 8;
/// `LayerStream`: a capture layer in `pid` now supplies this window's frames.
pub const KIND_LAYER_STREAM: u8 = 9;
/// `LayerGone`: the window no longer has a layer surface.
pub const KIND_LAYER_GONE: u8 = 10;

// ── Header offsets ─────────────────────────────────────────────

const OFFSET_MAGIC: usize = 0;
const OFFSET_VERSION: usize = 4;
const OFFSET_KIND: usize = 6;
const OFFSET_FLAGS: usize = 7;
const OFFSET_BODY_LEN: usize = 8;
const OFFSET_RESERVED: usize = 12;

/// `window(8) + seq(4) + width(4) + height(4) + fourcc(4) + modifier(8) +
/// plane_count(2)`.
const FRAME_FIXED_LEN: usize = 34;

/// One plane record: `offset u32, stride u32`.
const PLANE_LEN: usize = 8;

/// A layer binding body: `window(8) + pid(4) + codec(2) + reserved(2) +
/// width(4) + height(4) + fps(2) + bit_depth(1) + chroma(1)`.
const LAYER_STREAM_BODY_LEN: usize = 28;

/// One plane of a DMA-BUF: where its pixels start and how far apart its rows
/// are, both in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferPlane {
    /// Byte offset of the plane inside the buffer object.
    pub offset: u32,
    /// Bytes between the start of one row and the start of the next.
    pub stride: u32,
}

/// One committed compositor buffer, as nescope exports it.
///
/// The descriptors that go with it are not in here: they travel as the
/// datagram's ancillary data, in plane order followed by the sync fd, so the
/// frame and its fds cannot be separated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferFrame {
    /// The window this buffer shows.
    pub window: WindowId,
    /// Per-window frame sequence. The ack names it back.
    pub seq: u32,
    /// Buffer width in pixels.
    pub width: u32,
    /// Buffer height in pixels.
    pub height: u32,
    /// DRM fourcc of the buffer's format.
    pub fourcc: u32,
    /// DRM format modifier.
    pub modifier: u64,
    /// One entry per DMA-BUF plane, in the order their fds arrive.
    pub planes: Vec<BufferPlane>,
}

/// One window IPC message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowIpc {
    /// A window entered the catalog.
    Opened(WindowInfo),
    /// A catalogued window's metadata changed.
    Changed(WindowInfo),
    /// A window left the catalog.
    Closed(WindowId),
    /// The primary-window hint moved, or was cleared.
    Primary(Option<WindowId>),
    /// The host asks for that window's next committed buffer.
    BufferRequest(WindowId),
    /// The host no longer wants that window's buffers.
    BufferCancel(WindowId),
    /// One committed buffer, with its plane and sync descriptors.
    BufferFrame(BufferFrame),
    /// Every subscribed encoder has finished reading that frame.
    BufferAck {
        /// The window the acknowledged frame shows.
        window: WindowId,
        /// The frame sequence the ack is for.
        seq: u32,
    },
    /// A capture layer in `pid` supplies this window's frames.
    ///
    /// This is a **pid binding, not a source claim**: whether the window can be
    /// encoded from the layer is the catalog's `sources`, and whether the hub
    /// chooses it is `SourceMap`'s. This message only says whose layer
    /// datagrams carry the window, and what picture that layer's encoder
    /// produces.
    ///
    /// Sent when the `LAYER` bit turns on, and re-sent whenever the hub asks for
    /// the window with a [`Self::BufferRequest`] — a re-subscribe is what
    /// produces one — so a datagram lost to a full socket heals without a new
    /// catalog change. The pid is the credential pid the registry attributed
    /// the surface to, never a value a client wrote for itself. It holds until
    /// the matching [`Self::LayerGone`].
    ///
    /// `format` is required because the host cannot choose a codec or a picture
    /// from a profile: it can only carry the bytes the layer made, and a
    /// binding that named none would be an invitation to guess.
    LayerStream {
        /// The window the layer names.
        window: WindowId,
        /// The process the layer runs in.
        pid: u32,
        /// The picture the layer's encoder produces.
        format: LayerFormat,
    },
    /// The window no longer has a layer surface.
    LayerGone {
        /// The window whose layer stream ended.
        window: WindowId,
    },
}

impl WindowIpc {
    /// This message's kind byte.
    pub const fn kind(&self) -> u8 {
        match self {
            Self::Opened(_) => KIND_OPENED,
            Self::Changed(_) => KIND_CHANGED,
            Self::Closed(_) => KIND_CLOSED,
            Self::Primary(_) => KIND_PRIMARY,
            Self::BufferRequest(_) => KIND_BUFFER_REQUEST,
            Self::BufferCancel(_) => KIND_BUFFER_CANCEL,
            Self::BufferFrame(_) => KIND_BUFFER_FRAME,
            Self::BufferAck { .. } => KIND_BUFFER_ACK,
            Self::LayerStream { .. } => KIND_LAYER_STREAM,
            Self::LayerGone { .. } => KIND_LAYER_GONE,
        }
    }

    /// How many descriptors must travel with this message.
    ///
    /// A frame's planes in order, then one sync fd; every other message carries
    /// none. The sync fd is always required: a buffer without a fence is not a
    /// source, so there is no "frame with only planes" form on this wire.
    pub fn fd_count(&self) -> usize {
        match self {
            Self::BufferFrame(frame) => frame.planes.len() + 1,
            _ => 0,
        }
    }
}

/// Why a window IPC message could not be encoded, decoded or paired with its
/// descriptors.
///
/// One type for both the codec and the transport, so a caller that reads a
/// datagram has one thing to match on. Every variant names the bytes or the
/// count it was unhappy about: "malformed" leaves the far end guessing whether
/// it built the message wrong or the socket dropped something.
///
/// Not exhaustive: later versions add kinds and fields, and a caller should
/// match the cases it can act on rather than the whole list.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum WindowIpcError {
    /// Fewer bytes than the fixed header.
    #[error("window IPC message is {got} bytes, shorter than the {need}-byte header")]
    TruncatedHeader { need: usize, got: usize },

    /// The first four bytes were not `"N4W1"`. Refused before any field is
    /// read: a datagram from another protocol on the same socket is not a
    /// message this build can interpret.
    #[error("window IPC magic is {got:#010x}; expected {expected:#010x}")]
    BadMagic { got: u32, expected: u32 },

    /// A version this build does not speak.
    #[error("window IPC version {got} is not the {expected} this build speaks")]
    BadVersion { got: u16, expected: u16 },

    /// A kind byte this build does not define.
    #[error("window IPC kind {kind} is not a kind this build defines")]
    UnknownKind { kind: u8 },

    /// A reserved header field carried something other than zero.
    #[error("window IPC header {field} is reserved and must be zero, but is {value}")]
    ReservedField { field: &'static str, value: u64 },

    /// The header declared more body than the datagram holds.
    #[error("window IPC body declares {declared} bytes but only {got} arrived")]
    TruncatedBody { declared: usize, got: usize },

    /// Bytes after the body the header declared. On a seqpacket socket the
    /// datagram boundary is the frame, so this is a sender that framed two
    /// messages — or one wrong length — not a reader that should keep reading.
    #[error("{extra} bytes follow the end of the window IPC message")]
    TrailingBytes { extra: usize },

    /// A message past [`MAX_WINDOW_IPC`].
    #[error("window IPC message of {len} bytes is over the {max}-byte limit")]
    MessageTooLarge { len: usize, max: usize },

    /// A fixed-size body of the wrong width.
    #[error("window IPC {kind} body is {got} bytes; the value is {expected}")]
    BadBodyLength {
        kind: &'static str,
        expected: usize,
        got: usize,
    },

    /// A body that is either empty or one fixed value, and is neither.
    #[error("window IPC {kind} body is {len} bytes; it is either empty or {expected}")]
    BadOptionalBodyLength {
        kind: &'static str,
        expected: usize,
        len: usize,
    },

    /// A frame that describes no picture.
    #[error("window IPC buffer frame has no planes; a frame with no planes has no picture")]
    NoPlanes,

    /// A frame with more planes than this wire can carry descriptors for.
    #[error("window IPC buffer frame declares {declared} planes; this build carries at most {max}")]
    TooManyPlanes { declared: usize, max: usize },

    /// A frame field that names no picture.
    #[error("window IPC buffer frame {field} is zero")]
    ZeroFrameField { field: &'static str },

    /// A frame dimension past what any framebuffer can be.
    #[error("window IPC buffer frame {field} is {value}; the largest is {max}")]
    FrameFieldTooLarge {
        field: &'static str,
        value: u32,
        max: u32,
    },

    /// The kernel delivered a datagram longer than the receive buffer and cut
    /// it. Refused rather than decoded: the missing tail may hold the whole
    /// body, and a frame cut in half is not a smaller frame.
    #[error("window IPC datagram is longer than the {buffer}-byte receive buffer")]
    DatagramTruncated { buffer: usize },

    /// The kernel delivered more ancillary data than the receiver's buffer
    /// holds and cut it. The descriptors it did install are closed before this
    /// is returned; `fds` says how many were.
    #[error(
        "window IPC ancillary data overflows the receive buffer; {fds} descriptors were closed"
    )]
    AncillaryTruncated { fds: usize },

    /// A control message this wire does not define. Skipped, a message this
    /// build does not understand would still accompany a frame it does.
    #[error("window IPC datagram carries an undefined control message {kind} at level {level}")]
    UnknownAncillary { level: i32, kind: i32 },

    /// A descriptor count that does not match the message.
    #[error("window IPC message needs {expected} file descriptors but {got} were passed")]
    FdCountMismatch { expected: usize, got: usize },

    /// Window id 0 names nothing.
    #[error("window id 0 is not a window")]
    ZeroWindowId,

    /// A layer binding field that names no picture: codec id 0, or a zero
    /// width or height. A layer stream with no picture is not a smaller one;
    /// it is an encoder the host would have to guess a decoder for.
    #[error("window IPC layer stream {field} is zero; a layer stream names a picture")]
    ZeroLayerField { field: &'static str },

    /// The nested [`WindowInfo`] record was refused. The control codec's own
    /// error is kept, so a title that is not UTF-8 or a zero field is named
    /// exactly as the control wire names it.
    #[error("window IPC window info refused: {0}")]
    WindowInfo(WireError),
}

impl From<WireError> for WindowIpcError {
    fn from(error: WireError) -> Self {
        Self::WindowInfo(error)
    }
}

/// Encode one message into one datagram.
///
/// # Errors
///
/// Window id 0, a [`WindowInfo`] the control codec refuses, a frame with no
/// planes or past [`MAX_WINDOW_IPC_PLANES`], or a body past [`MAX_WINDOW_IPC`].
/// A refused message returns no bytes at all.
pub fn encode_window_ipc(message: &WindowIpc) -> Result<Vec<u8>, WindowIpcError> {
    let body = message_body(message)?;
    let len = WINDOW_IPC_HEADER_LEN + body.len();
    if len > MAX_WINDOW_IPC {
        return Err(WindowIpcError::MessageTooLarge {
            len,
            max: MAX_WINDOW_IPC,
        });
    }

    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(&WINDOW_IPC_MAGIC.to_le_bytes());
    out.extend_from_slice(&WINDOW_IPC_VERSION.to_le_bytes());
    out.push(message.kind());
    out.push(0);
    // The body already fits `MAX_WINDOW_IPC`, so the cast cannot lose bits.
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    debug_assert_eq!(out.len(), WINDOW_IPC_HEADER_LEN);
    out.extend_from_slice(&body);
    Ok(out)
}

/// Decode exactly one datagram into one message.
///
/// # Errors
///
/// Every refusal in the module documentation: magic, version, kind, reserved
/// bytes, a body length that disagrees with the datagram, a body the wrong size
/// for its kind, window id 0, and a plane count past
/// [`MAX_WINDOW_IPC_PLANES`].
pub fn decode_window_ipc(bytes: &[u8]) -> Result<WindowIpc, WindowIpcError> {
    if bytes.len() > MAX_WINDOW_IPC {
        return Err(WindowIpcError::MessageTooLarge {
            len: bytes.len(),
            max: MAX_WINDOW_IPC,
        });
    }
    if bytes.len() < WINDOW_IPC_HEADER_LEN {
        return Err(WindowIpcError::TruncatedHeader {
            need: WINDOW_IPC_HEADER_LEN,
            got: bytes.len(),
        });
    }

    let magic = u32_at(bytes, OFFSET_MAGIC);
    if magic != WINDOW_IPC_MAGIC {
        return Err(WindowIpcError::BadMagic {
            got: magic,
            expected: WINDOW_IPC_MAGIC,
        });
    }

    let version = u16::from_le_bytes([bytes[OFFSET_VERSION], bytes[OFFSET_VERSION + 1]]);
    if version != WINDOW_IPC_VERSION {
        return Err(WindowIpcError::BadVersion {
            got: version,
            expected: WINDOW_IPC_VERSION,
        });
    }

    let flags = bytes[OFFSET_FLAGS];
    if flags != 0 {
        return Err(WindowIpcError::ReservedField {
            field: "flags",
            value: u64::from(flags),
        });
    }
    let reserved = u32_at(bytes, OFFSET_RESERVED);
    if reserved != 0 {
        return Err(WindowIpcError::ReservedField {
            field: "reserved",
            value: u64::from(reserved),
        });
    }

    let kind = bytes[OFFSET_KIND];
    let declared = u32_at(bytes, OFFSET_BODY_LEN) as usize;
    let body = &bytes[WINDOW_IPC_HEADER_LEN..];
    if body.len() < declared {
        return Err(WindowIpcError::TruncatedBody {
            declared,
            got: body.len(),
        });
    }
    if body.len() > declared {
        return Err(WindowIpcError::TrailingBytes {
            extra: body.len() - declared,
        });
    }
    decode_body(kind, body)
}

/// One variant's body, before the header frames it.
fn message_body(message: &WindowIpc) -> Result<Vec<u8>, WindowIpcError> {
    Ok(match message {
        WindowIpc::Opened(info) | WindowIpc::Changed(info) => {
            // Checked here as well as in the record codec, so every variant
            // reports the same refusal for the same mistake.
            check_window(info.id)?;
            window_info_value(info)?
        }
        WindowIpc::Closed(window) => {
            check_window(*window)?;
            window.to_le_bytes().to_vec()
        }
        WindowIpc::Primary(window) => match window {
            Some(window) => {
                check_window(*window)?;
                window.to_le_bytes().to_vec()
            }
            None => Vec::new(),
        },
        WindowIpc::BufferRequest(window) | WindowIpc::BufferCancel(window) => {
            check_window(*window)?;
            window.to_le_bytes().to_vec()
        }
        WindowIpc::BufferFrame(frame) => frame_body(frame)?,
        WindowIpc::BufferAck { window, seq } => {
            check_window(*window)?;
            let mut body = Vec::with_capacity(12);
            body.extend_from_slice(&window.to_le_bytes());
            body.extend_from_slice(&seq.to_le_bytes());
            body
        }
        WindowIpc::LayerStream {
            window,
            pid,
            format,
        } => {
            check_window(*window)?;
            check_layer_picture(format)?;
            let mut body = Vec::with_capacity(LAYER_STREAM_BODY_LEN);
            body.extend_from_slice(&window.to_le_bytes());
            body.extend_from_slice(&pid.to_le_bytes());
            body.extend_from_slice(&format.codec_id.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            body.extend_from_slice(&format.width.to_le_bytes());
            body.extend_from_slice(&format.height.to_le_bytes());
            body.extend_from_slice(&format.fps.to_le_bytes());
            body.push(format.bit_depth);
            body.push(format.chroma);
            debug_assert_eq!(body.len(), LAYER_STREAM_BODY_LEN);
            body
        }
        WindowIpc::LayerGone { window } => {
            check_window(*window)?;
            window.to_le_bytes().to_vec()
        }
    })
}

/// A frame's body, fixed part then one record per plane.
fn frame_body(frame: &BufferFrame) -> Result<Vec<u8>, WindowIpcError> {
    check_window(frame.window)?;
    if frame.planes.is_empty() {
        return Err(WindowIpcError::NoPlanes);
    }
    if frame.planes.len() > MAX_WINDOW_IPC_PLANES {
        return Err(WindowIpcError::TooManyPlanes {
            declared: frame.planes.len(),
            max: MAX_WINDOW_IPC_PLANES,
        });
    }
    check_frame_fields(frame)?;

    let mut body = Vec::with_capacity(FRAME_FIXED_LEN + PLANE_LEN * frame.planes.len());
    body.extend_from_slice(&frame.window.to_le_bytes());
    body.extend_from_slice(&frame.seq.to_le_bytes());
    body.extend_from_slice(&frame.width.to_le_bytes());
    body.extend_from_slice(&frame.height.to_le_bytes());
    body.extend_from_slice(&frame.fourcc.to_le_bytes());
    body.extend_from_slice(&frame.modifier.to_le_bytes());
    // Checked against `MAX_WINDOW_IPC_PLANES` above, so this cannot lose bits.
    body.extend_from_slice(&(frame.planes.len() as u16).to_le_bytes());
    debug_assert_eq!(body.len(), FRAME_FIXED_LEN);
    for plane in &frame.planes {
        body.extend_from_slice(&plane.offset.to_le_bytes());
        body.extend_from_slice(&plane.stride.to_le_bytes());
    }
    Ok(body)
}

/// One kind's body.
fn decode_body(kind: u8, body: &[u8]) -> Result<WindowIpc, WindowIpcError> {
    match kind {
        KIND_OPENED => Ok(WindowIpc::Opened(decode_window_info(body)?)),
        KIND_CHANGED => Ok(WindowIpc::Changed(decode_window_info(body)?)),
        KIND_CLOSED => Ok(WindowIpc::Closed(window_of(kind, body)?)),
        KIND_PRIMARY => match body.len() {
            0 => Ok(WindowIpc::Primary(None)),
            8 => Ok(WindowIpc::Primary(Some(window_of(kind, body)?))),
            len => Err(WindowIpcError::BadOptionalBodyLength {
                kind: kind_name(kind),
                expected: 8,
                len,
            }),
        },
        KIND_BUFFER_REQUEST => Ok(WindowIpc::BufferRequest(window_of(kind, body)?)),
        KIND_BUFFER_CANCEL => Ok(WindowIpc::BufferCancel(window_of(kind, body)?)),
        KIND_BUFFER_FRAME => Ok(WindowIpc::BufferFrame(decode_frame(body)?)),
        KIND_BUFFER_ACK => {
            if body.len() != 12 {
                return Err(WindowIpcError::BadBodyLength {
                    kind: kind_name(kind),
                    expected: 12,
                    got: body.len(),
                });
            }
            let window = u64_at(body, 0);
            check_window(window)?;
            let seq = u32_at(body, 8);
            Ok(WindowIpc::BufferAck { window, seq })
        }
        KIND_LAYER_STREAM => {
            // window u64, pid u32, then the layer's picture: twenty-eight bytes
            // in all, so a body without the format is a `LayerGone` mistake,
            // not a `LayerStream` with an unknown picture.
            if body.len() != LAYER_STREAM_BODY_LEN {
                return Err(WindowIpcError::BadBodyLength {
                    kind: kind_name(kind),
                    expected: LAYER_STREAM_BODY_LEN,
                    got: body.len(),
                });
            }
            let window = u64_at(body, 0);
            check_window(window)?;
            if body[14] != 0 || body[15] != 0 {
                return Err(WindowIpcError::ReservedField {
                    field: "layer stream reserved",
                    value: u64::from(u16::from_le_bytes([body[14], body[15]])),
                });
            }
            let format = LayerFormat {
                codec_id: u16::from_le_bytes([body[12], body[13]]),
                width: u32_at(body, 16),
                height: u32_at(body, 20),
                fps: u16::from_le_bytes([body[24], body[25]]),
                bit_depth: body[26],
                chroma: body[27],
            };
            check_layer_picture(&format)?;
            Ok(WindowIpc::LayerStream {
                window,
                pid: u32_at(body, 8),
                format,
            })
        }
        KIND_LAYER_GONE => Ok(WindowIpc::LayerGone {
            window: window_of(kind, body)?,
        }),
        kind => Err(WindowIpcError::UnknownKind { kind }),
    }
}

/// A body that is exactly one window id.
fn window_of(kind: u8, body: &[u8]) -> Result<WindowId, WindowIpcError> {
    if body.len() != 8 {
        return Err(WindowIpcError::BadBodyLength {
            kind: kind_name(kind),
            expected: 8,
            got: body.len(),
        });
    }
    let window = u64_at(body, 0);
    check_window(window)?;
    Ok(window)
}

/// One little-endian `u32` from bytes already checked to hold it.
fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// One little-endian `u64` from bytes already checked to hold it.
fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

/// A frame's body: the fixed part, then exactly `plane_count` records.
fn decode_frame(body: &[u8]) -> Result<BufferFrame, WindowIpcError> {
    if body.len() < FRAME_FIXED_LEN {
        return Err(WindowIpcError::BadBodyLength {
            kind: kind_name(KIND_BUFFER_FRAME),
            expected: FRAME_FIXED_LEN,
            got: body.len(),
        });
    }
    let count = usize::from(u16::from_le_bytes([body[32], body[33]]));
    if count == 0 {
        return Err(WindowIpcError::NoPlanes);
    }
    if count > MAX_WINDOW_IPC_PLANES {
        return Err(WindowIpcError::TooManyPlanes {
            declared: count,
            max: MAX_WINDOW_IPC_PLANES,
        });
    }

    let expected = FRAME_FIXED_LEN + PLANE_LEN * count;
    if body.len() != expected {
        return Err(WindowIpcError::BadBodyLength {
            kind: kind_name(KIND_BUFFER_FRAME),
            expected,
            got: body.len(),
        });
    }

    let window = u64_at(body, 0);
    check_window(window)?;
    let modifier = u64_at(body, 24);
    let planes: Vec<BufferPlane> = (0..count)
        .map(|plane| {
            let offset = FRAME_FIXED_LEN + PLANE_LEN * plane;
            BufferPlane {
                offset: u32_at(body, offset),
                stride: u32_at(body, offset + 4),
            }
        })
        .collect();

    let frame = BufferFrame {
        window,
        seq: u32_at(body, 8),
        width: u32_at(body, 12),
        height: u32_at(body, 16),
        fourcc: u32_at(body, 20),
        modifier,
        planes,
    };
    // The decoder applies the same refusal as the encoder: a sender must not be
    // able to put a frame on the wire that its own reader would refuse, and a
    // reader must refuse one from a sender that did not check.
    check_frame_fields(&frame)?;
    Ok(frame)
}

/// A frame's dimensions and strides must describe a picture.
///
/// Zero is not a small picture: a zero-width, zero-height or zero-stride plane
/// has no rows to read and would import as an empty or unbound image. The
/// dimension ceiling is the framebuffer bound, not a codec profile. Offsets are
/// deliberately not checked: the buffer's total size is not on the wire, so an
/// offset cannot be judged without inventing one.
fn check_frame_fields(frame: &BufferFrame) -> Result<(), WindowIpcError> {
    for (field, value) in [("width", frame.width), ("height", frame.height)] {
        if value == 0 {
            return Err(WindowIpcError::ZeroFrameField { field });
        }
        if value > MAX_WINDOW_IPC_DIMENSION {
            return Err(WindowIpcError::FrameFieldTooLarge {
                field,
                value,
                max: MAX_WINDOW_IPC_DIMENSION,
            });
        }
    }
    if frame.planes.iter().any(|plane| plane.stride == 0) {
        return Err(WindowIpcError::ZeroFrameField { field: "stride" });
    }
    Ok(())
}

/// A layer binding's picture must name a codec and an extent.
///
/// Zero is not a small picture: a codec id of 0 names no decoder, and a zero
/// width or height has no rows to read. The encoder applies the same refusal as
/// the decoder so this build cannot put a binding on the wire that its own
/// reader would drop.
fn check_layer_picture(format: &LayerFormat) -> Result<(), WindowIpcError> {
    if format.codec_id == 0 {
        return Err(WindowIpcError::ZeroLayerField { field: "codec id" });
    }
    for (field, value) in [("width", format.width), ("height", format.height)] {
        if value == 0 {
            return Err(WindowIpcError::ZeroLayerField { field });
        }
    }
    Ok(())
}

/// Window id 0 names nothing, on this wire as on the control wire.
fn check_window(window: WindowId) -> Result<(), WindowIpcError> {
    check_window_id(window).map_err(|_| WindowIpcError::ZeroWindowId)
}

/// What a kind byte is called in an error message.
fn kind_name(kind: u8) -> &'static str {
    match kind {
        KIND_OPENED => "opened",
        KIND_CHANGED => "changed",
        KIND_CLOSED => "closed",
        KIND_PRIMARY => "primary",
        KIND_BUFFER_REQUEST => "buffer request",
        KIND_BUFFER_CANCEL => "buffer cancel",
        KIND_BUFFER_FRAME => "buffer frame",
        KIND_BUFFER_ACK => "buffer ack",
        KIND_LAYER_STREAM => "layer stream",
        KIND_LAYER_GONE => "layer gone",
        _ => "unknown",
    }
}

/// Encode one message and send it as one datagram with its descriptors.
///
/// `fds` must be exactly [`WindowIpc::fd_count`] long: the plane fds in plane
/// order, then the sync fd, for a [`WindowIpc::BufferFrame`]; empty otherwise.
/// The message is encoded before the socket is touched, so a refused message
/// puts no bytes on the wire.
///
/// # Errors
///
/// [`io::ErrorKind::InvalidInput`] carrying the codec's or the descriptor
/// count's refusal, and whatever the socket reports.
pub fn send_window_ipc(
    socket: &UnixDatagram,
    message: &WindowIpc,
    fds: &[RawFd],
) -> io::Result<()> {
    let bytes = encode_window_ipc(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let expected = message.fd_count();
    if fds.len() != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            WindowIpcError::FdCountMismatch {
                expected,
                got: fds.len(),
            },
        ));
    }

    let iov = [io::IoSlice::new(&bytes)];
    let cmsgs: Vec<ControlMessage<'_>> = if fds.is_empty() {
        Vec::new()
    } else {
        // One `ScmRights` for the whole list: several would be interpreted
        // differently across kernels.
        vec![ControlMessage::ScmRights(fds)]
    };
    let sent = sendmsg(
        socket.as_raw_fd(),
        &iov,
        &cmsgs,
        MsgFlags::empty(),
        None::<&()>,
    )
    .map_err(io::Error::from)?;
    if sent != bytes.len() {
        // A seqpacket send is all or nothing; a short one means the message was
        // cut, and the receiver would refuse it as truncated anyway.
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            format!(
                "window IPC datagram of {} bytes was truncated to {sent} by the socket",
                bytes.len()
            ),
        ));
    }
    Ok(())
}

/// Receive one datagram, its message and its descriptors.
///
/// `buf` is the caller's receive buffer; a `MAX_WINDOW_IPC`-byte one always
/// holds a whole datagram. Nothing larger than the descriptor array is
/// allocated here.
///
/// # Errors
///
/// [`io::ErrorKind::InvalidInput`] when `buf` cannot hold a header,
/// [`io::ErrorKind::UnexpectedEof`] when the peer closed its write half,
/// [`io::ErrorKind::InvalidData`] for every codec refusal, a truncated datagram
/// or ancillary buffer, an undefined control message, and a descriptor count
/// that is not the message's `fd_count`, and whatever the socket reports.
///
/// A zero-byte read is split into the two things it can mean. Linux's AF_UNIX
/// seqpacket sets no `MSG_EOR` even for a non-empty message, so the codec
/// inspects the queue after the read: a sticky zero is EOF, while a consumed
/// empty datagram leaves `EAGAIN` (or a queued message) behind. EOF is
/// `UnexpectedEof`; a live peer's empty datagram is malformed `InvalidData` and
/// does not end the connection.
///
/// Every descriptor the kernel installed is owned by this function before any
/// flag or field is examined, so a refusal closes them instead of leaking them.
pub fn recv_window_ipc(
    socket: &UnixDatagram,
    buf: &mut [u8],
) -> io::Result<(WindowIpc, Vec<OwnedFd>)> {
    if buf.len() < WINDOW_IPC_HEADER_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "window IPC receive buffer is {} bytes; a header is {WINDOW_IPC_HEADER_LEN}",
                buf.len()
            ),
        ));
    }

    // `u64` words, so the kernel writes `cmsghdr`s into an aligned buffer. The
    // space is for the wire's descriptors plus the control messages the
    // receiver's own socket options add, not the wire's descriptors alone.
    let mut control = vec![0u64; ancillary_space().div_ceil(core::mem::size_of::<u64>())];
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut mhdr = libc::msghdr {
        msg_name: std::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: &mut iov,
        msg_iovlen: 1,
        msg_control: control.as_mut_ptr().cast(),
        msg_controllen: control.len() * core::mem::size_of::<u64>(),
        msg_flags: 0,
    };
    // SAFETY: `mhdr` names `buf` and `control`, both live across the call, and
    // every length is exactly its buffer's length.
    let received = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut mhdr, libc::MSG_CMSG_CLOEXEC) };
    if received < 0 {
        return Err(io::Error::last_os_error());
    }

    // Ownership first. The kernel has installed these descriptors in this
    // process, and this list is the only handle that can close them: checking a
    // truncation flag before wrapping them is what leaks a refused frame.
    let fds = ancillary_fds(&mhdr).map_err(refusal)?;

    if mhdr.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(refusal(WindowIpcError::AncillaryTruncated {
            fds: fds.len(),
        }));
    }
    if mhdr.msg_flags & libc::MSG_TRUNC != 0 {
        return Err(refusal(WindowIpcError::DatagramTruncated {
            buffer: buf.len(),
        }));
    }

    let got = received as usize;
    if got > buf.len() {
        // `MSG_TRUNC` is the only way a datagram outgrows the buffer and it
        // returned above; this keeps the slice in bounds regardless.
        return Err(refusal(WindowIpcError::DatagramTruncated {
            buffer: buf.len(),
        }));
    }
    if received == 0 && queue_at_eof(socket) {
        // Linux's AF_UNIX seqpacket does not set `MSG_EOR` — not even for a
        // non-empty message — so a zero-length datagram and EOF are the same
        // bytes in `recvmsg`. They differ afterwards: EOF is sticky, so a
        // non-blocking peek returns zero again, while a consumed empty
        // datagram leaves an empty queue and the peek returns `EAGAIN` (or
        // the next message's bytes). A peer that shut down its write half
        // must be a disconnect, not a malformed message the caller retries
        // forever.
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "window IPC peer closed the connection",
        ));
    }
    let message = decode_window_ipc(&buf[..got]).map_err(refusal)?;
    let expected = message.fd_count();
    if fds.len() != expected {
        // `fds` is dropped here, which closes every descriptor it owns.
        return Err(refusal(WindowIpcError::FdCountMismatch {
            expected,
            got: fds.len(),
        }));
    }
    Ok((message, fds))
}

/// Whether a zero-byte read left the receive queue at end of file.
///
/// Called only after `recvmsg` returned zero. A non-blocking peek then returns
/// zero again while the peer has shut its write half (EOF is sticky), and
/// `EAGAIN` (or a byte of a queued message) when the zero bytes were a consumed
/// empty datagram. `MSG_DONTWAIT` is set explicitly so a blocking caller's
/// socket does not wait here.
///
/// The one case this cannot separate is two empty datagrams queued back to
/// back: after the first, the peek sees the second and reports zero. A
/// zero-length message is malformed on this wire (the header is 16 bytes), so
/// treating that pattern as a disconnect loses nothing a caller could use.
fn queue_at_eof(socket: &UnixDatagram) -> bool {
    let mut byte = 0u8;
    let mut iov = libc::iovec {
        iov_base: (&mut byte as *mut u8).cast(),
        iov_len: 1,
    };
    // SAFETY: `mhdr` is a zeroed header whose only populated fields name the
    // live one-byte `iov`; no control buffer or address is requested.
    let mut mhdr: libc::msghdr = unsafe { core::mem::zeroed() };
    mhdr.msg_iov = &mut iov;
    mhdr.msg_iovlen = 1;
    // SAFETY: the socket is live and the header describes `iov`.
    let peeked = unsafe {
        libc::recvmsg(
            socket.as_raw_fd(),
            &mut mhdr,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    peeked == 0
}

/// How much ancillary space one datagram may need.
///
/// The wire's descriptors plus the control messages the receiving socket can be
/// asked to add: `SO_PASSCRED` credentials, and one timestamp for a socket with
/// timestamping enabled. The kernel may deliver those alongside the
/// `SCM_RIGHTS`; a buffer sized for the descriptors alone reports `MSG_CTRUNC`
/// for a perfectly good frame the moment credentials are enabled.
fn ancillary_space() -> usize {
    nix::sys::socket::cmsg_space::<[RawFd; MAX_WINDOW_IPC_FDS]>()
        + nix::sys::socket::cmsg_space::<libc::ucred>()
        + nix::sys::socket::cmsg_space::<libc::timespec>()
}

/// Take ownership of every descriptor in a received control buffer.
///
/// Walks the buffer the kernel filled with `CMSG_FIRSTHDR`/`CMSG_NXTHDR` rather
/// than a parsed iterator: the iterator refuses to run once the control data is
/// truncated, and the descriptors that did fit are exactly the ones that must
/// still be closed. The kernel copies as many descriptors as fit and sets
/// `MSG_CTRUNC`, so this is the path a hostile or oversized frame takes.
///
/// Known control messages are ignored — credentials and timestamps are the
/// receiver's own socket options talking, not part of this wire. Any other
/// level or type is refused; descriptors collected so far are closed by being
/// dropped.
fn ancillary_fds(mhdr: &libc::msghdr) -> Result<Vec<OwnedFd>, WindowIpcError> {
    let mut fds = Vec::new();
    // SAFETY: the walk reads only headers the kernel wrote inside
    // `msg_control`/`msg_controllen`; `CMSG_NXTHDR` stops at that bound.
    let mut header = unsafe { libc::CMSG_FIRSTHDR(mhdr) };
    while !header.is_null() {
        // SAFETY: `header` points inside the kernel-filled control buffer.
        let cmsg = unsafe { &*header };
        if cmsg.cmsg_level != libc::SOL_SOCKET {
            return Err(WindowIpcError::UnknownAncillary {
                level: cmsg.cmsg_level,
                kind: cmsg.cmsg_type,
            });
        }
        match cmsg.cmsg_type {
            libc::SCM_RIGHTS => {
                // SAFETY: `CMSG_LEN(0)` is the header's own length, so what
                // remains is the descriptor array the kernel wrote.
                let payload = cmsg
                    .cmsg_len
                    .saturating_sub(unsafe { libc::CMSG_LEN(0) } as usize);
                let count = payload / core::mem::size_of::<RawFd>();
                // SAFETY: a kernel-written `SCM_RIGHTS` holds `count` integers
                // at `CMSG_DATA`, inside the same control buffer.
                let data = unsafe { libc::CMSG_DATA(header).cast::<RawFd>() };
                for index in 0..count {
                    // SAFETY: the kernel installed this descriptor in this
                    // process for this message; nothing else owns it.
                    let fd = unsafe { *data.add(index) };
                    fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
                }
            }
            libc::SCM_CREDENTIALS
            | libc::SCM_TIMESTAMP
            | libc::SCM_TIMESTAMPNS
            | libc::SCM_TIMESTAMPING => {}
            kind => {
                return Err(WindowIpcError::UnknownAncillary {
                    level: cmsg.cmsg_level,
                    kind,
                });
            }
        }
        // SAFETY: the same walk; null once the next header would not fit.
        header = unsafe { libc::CMSG_NXTHDR(mhdr, header) };
    }
    Ok(fds)
}

/// A typed refusal carried as an `io::Error`.
fn refusal(error: WindowIpcError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
    use std::os::unix::net::UnixDatagram;

    use nix::sys::socket::{
        AddressFamily, ControlMessage, MsgFlags, SockFlag, SockType, sendmsg, socketpair,
    };
    use nix::sys::stat::fstat;
    use nix::unistd::pipe;

    use super::*;
    use crate::v4::control::{
        CaptureSources, TAG_WINDOW_ID, TAG_WINDOW_TITLE, WindowInfo, WindowRole,
    };
    use crate::v4::ids::WindowId;
    use crate::v4::wire::{find_tlv, read_tlvs};

    fn window(id: WindowId) -> WindowInfo {
        WindowInfo {
            id,
            title: "Blender".to_string(),
            app_id: Some("org.blender.Blender".to_string()),
            role: WindowRole::Regular,
            width: 1920,
            height: 1080,
            focused: true,
            fullscreen: false,
            primary: true,
            sources: CaptureSources::COMPOSITOR,
            has_overlays: false,
        }
    }

    fn frame() -> BufferFrame {
        BufferFrame {
            window: 7,
            seq: 42,
            width: 1920,
            height: 1080,
            fourcc: 0x3432_5241,
            modifier: 0x0100_0000_0000_0001,
            planes: vec![
                BufferPlane {
                    offset: 0,
                    stride: 7_680,
                },
                BufferPlane {
                    offset: 8_294_400,
                    stride: 3_840,
                },
            ],
        }
    }

    /// The picture a layer binding carries in these tests.
    fn layer_format() -> LayerFormat {
        LayerFormat {
            codec_id: crate::v4::codec::CODEC_ID_H264,
            width: 1920,
            height: 1080,
            fps: 60,
            bit_depth: 8,
            chroma: 0,
        }
    }

    /// A connected `SOCK_SEQPACKET` pair. `UnixDatagram::pair` is
    /// `SOCK_DGRAM`, which does not preserve a message's ancillary fds with the
    /// message, so the tests use the real socket type the transport names.
    fn seqpacket_pair() -> (UnixDatagram, UnixDatagram) {
        let (a, b) = socketpair(
            AddressFamily::Unix,
            SockType::SeqPacket,
            None,
            SockFlag::empty(),
        )
        .expect("a SOCK_SEQPACKET pair");
        // SAFETY: both descriptors were created for this test and are owned
        // here; `UnixDatagram` is the std wrapper for a connected unix socket.
        unsafe {
            (
                UnixDatagram::from_raw_fd(a.into_raw_fd()),
                UnixDatagram::from_raw_fd(b.into_raw_fd()),
            )
        }
    }

    /// `n` independent pipe read ends, each with its own inode, so a received
    /// descriptor can be identified by identity rather than by number.
    fn pipes(n: usize) -> Vec<OwnedFd> {
        (0..n)
            .map(|_| {
                let (read, write) = pipe().expect("a pipe");
                drop(write);
                read
            })
            .collect()
    }

    fn raw(fds: &[OwnedFd]) -> Vec<RawFd> {
        fds.iter().map(AsRawFd::as_raw_fd).collect()
    }

    fn inode(fd: impl AsFd) -> u64 {
        fstat(fd).expect("fstat").st_ino
    }

    /// How many descriptors in this process refer to one of `inodes`.
    ///
    /// Counting `/proc/self/fd` outright would see every other test's pipes,
    /// because cargo runs tests in parallel threads. Limiting the count to the
    /// inodes this test sent makes the check about this datagram alone: a
    /// descriptor the kernel installed for it points at one of these pipes, and
    /// a leaked one keeps pointing at it after the refusal.
    fn fds_referencing(inodes: &[u64]) -> usize {
        std::fs::read_dir("/proc/self/fd")
            .expect("procfs lists this process's descriptors")
            .filter_map(Result::ok)
            .filter_map(|entry| std::fs::read_link(entry.path()).ok())
            .filter(|target| {
                let target = target.to_string_lossy();
                target
                    .strip_prefix("pipe:[")
                    .and_then(|rest| rest.strip_suffix(']'))
                    .and_then(|inode| inode.parse::<u64>().ok())
                    .is_some_and(|inode| inodes.contains(&inode))
            })
            .count()
    }

    fn inodes(fds: &[OwnedFd]) -> Vec<u64> {
        fds.iter().map(inode).collect()
    }

    /// The typed refusal an `io::Error` carries.
    fn typed(error: &io::Error) -> &WindowIpcError {
        error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<WindowIpcError>())
            .unwrap_or_else(|| panic!("{error} carries no typed window IPC refusal"))
    }

    /// Attach `fds` to `bytes` without the codec's own fd-count check, so the
    /// receive side is exercised by a sender that does not agree with it.
    fn send_raw(socket: &UnixDatagram, bytes: &[u8], fds: &[RawFd]) {
        let iov = [io::IoSlice::new(bytes)];
        let cmsgs = [ControlMessage::ScmRights(fds)];
        sendmsg(
            socket.as_raw_fd(),
            &iov,
            &cmsgs,
            MsgFlags::empty(),
            None::<&()>,
        )
        .expect("sends an unfenced datagram");
    }

    #[test]
    fn catalog_messages_round_trip() {
        let messages = [
            WindowIpc::Opened(window(5)),
            WindowIpc::Changed(WindowInfo {
                focused: false,
                primary: false,
                ..window(9)
            }),
            WindowIpc::Closed(9),
            WindowIpc::Primary(Some(11)),
            WindowIpc::Primary(None),
        ];

        for message in &messages {
            let bytes = encode_window_ipc(message).expect("encodes");
            assert_eq!(&bytes[0..4], &WINDOW_IPC_MAGIC.to_le_bytes());
            assert_eq!(
                u16::from_le_bytes([bytes[4], bytes[5]]),
                WINDOW_IPC_VERSION,
                "the header names the version this build speaks"
            );
            assert_eq!(
                decode_window_ipc(&bytes).expect("decodes"),
                *message,
                "every field of {message:?} survives"
            );
        }

        // The record is the control wire's own `WindowInfo` TLV list, not a
        // second set of field tags: the body *is* the nested value the control
        // codec produces, because the header's body length already frames it.
        let bytes = encode_window_ipc(&WindowIpc::Opened(window(5))).expect("encodes");
        let body = &bytes[WINDOW_IPC_HEADER_LEN..];
        let record = read_tlvs(body).expect("the body is the control wire's TLV record");
        assert_eq!(
            find_tlv(&record, TAG_WINDOW_ID),
            Some(&5u64.to_le_bytes()[..])
        );
        assert_eq!(
            find_tlv(&record, TAG_WINDOW_TITLE),
            Some(b"Blender".as_slice())
        );
        assert!(
            record
                .iter()
                .all(|tlv| (0x026E..=0x0278).contains(&tlv.tag)),
            "no field tag is invented for the window IPC"
        );
    }

    #[test]
    fn a_buffer_frame_round_trips_with_planes_and_fds() {
        let frame = frame();
        let message = WindowIpc::BufferFrame(frame.clone());
        let bytes = encode_window_ipc(&message).expect("encodes");

        // Offsets asserted, not only a round trip: a field at the wrong offset
        // still round-trips through this build's own decoder.
        let body = &bytes[WINDOW_IPC_HEADER_LEN..];
        assert_eq!(&body[0..8], &frame.window.to_le_bytes());
        assert_eq!(&body[8..12], &frame.seq.to_le_bytes());
        assert_eq!(&body[12..16], &frame.width.to_le_bytes());
        assert_eq!(&body[16..20], &frame.height.to_le_bytes());
        assert_eq!(&body[20..24], &frame.fourcc.to_le_bytes());
        assert_eq!(&body[24..32], &frame.modifier.to_le_bytes());
        assert_eq!(&body[32..34], &2u16.to_le_bytes(), "plane count");
        assert_eq!(&body[34..38], &frame.planes[0].offset.to_le_bytes());
        assert_eq!(&body[38..42], &frame.planes[0].stride.to_le_bytes());
        assert_eq!(&body[42..46], &frame.planes[1].offset.to_le_bytes());
        assert_eq!(&body[46..50], &frame.planes[1].stride.to_le_bytes());
        assert_eq!(body.len(), 50, "34 fixed bytes then eight per plane");

        assert_eq!(decode_window_ipc(&bytes).expect("decodes"), message);

        // Over a real `SOCK_SEQPACKET` socket: the plane fds in plane order,
        // then the sync fd.
        let (sender, receiver) = seqpacket_pair();
        let fds = pipes(3);
        send_window_ipc(&sender, &message, &raw(&fds)).expect("sends the frame and its fds");

        let mut buf = vec![0u8; MAX_WINDOW_IPC];
        let (got, received) = recv_window_ipc(&receiver, &mut buf).expect("receives");
        assert_eq!(got, message, "the datagram and its message agree");
        assert_eq!(received.len(), 3, "two plane fds then one sync fd");

        let sent: Vec<u64> = fds.iter().map(inode).collect();
        let arrived: Vec<u64> = received.iter().map(inode).collect();
        assert_eq!(
            arrived, sent,
            "a descriptor keeps its position: planes first, sync last"
        );
    }

    #[test]
    fn a_buffer_frame_with_the_wrong_fd_count_is_refused() {
        let message = WindowIpc::BufferFrame(frame());
        let (sender, receiver) = seqpacket_pair();
        let mut buf = vec![0u8; MAX_WINDOW_IPC];

        // A frame with two planes needs three descriptors; two is not three.
        let too_few = pipes(2);
        let err = send_window_ipc(&sender, &message, &raw(&too_few))
            .expect_err("a frame with two planes needs three fds");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains('3'), "{err}");

        // And four is not three either: the extra descriptor is never dropped
        // by the receiver, it is refused before the message is sent.
        let too_many = pipes(4);
        let err =
            send_window_ipc(&sender, &message, &raw(&too_many)).expect_err("four fds is not three");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // The receive side is the authority: a sender that bypasses the codec's
        // check must not have its frame accepted.
        let bytes = encode_window_ipc(&message).expect("encodes");
        sender
            .send(&bytes)
            .expect("a frame with no fds is still one datagram");
        let err = recv_window_ipc(&receiver, &mut buf).expect_err("no fds is not three");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            typed(&err),
            &WindowIpcError::FdCountMismatch {
                expected: 3,
                got: 0,
            },
            "the refusal names the count it wanted"
        );

        let two = pipes(2);
        let watched = inodes(&two);
        send_raw(&sender, &bytes, &raw(&two));
        let before = fds_referencing(&watched);
        let err = recv_window_ipc(&receiver, &mut buf).expect_err("two fds is not three");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            typed(&err),
            &WindowIpcError::FdCountMismatch {
                expected: 3,
                got: 2,
            }
        );
        assert_eq!(
            fds_referencing(&watched),
            before,
            "the two delivered descriptors were closed"
        );

        let four = pipes(4);
        let watched = inodes(&four);
        send_raw(&sender, &bytes, &raw(&four));
        let before = fds_referencing(&watched);
        let err = recv_window_ipc(&receiver, &mut buf).expect_err("four fds is not three");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            typed(&err),
            &WindowIpcError::FdCountMismatch {
                expected: 3,
                got: 4,
            }
        );
        assert_eq!(
            fds_referencing(&watched),
            before,
            "all four delivered descriptors were closed"
        );

        // The right count arrives intact.
        let right = pipes(3);
        let watched = inodes(&right);
        send_window_ipc(&sender, &message, &raw(&right)).expect("sends");
        let before = fds_referencing(&watched);
        let (got, fds) = recv_window_ipc(&receiver, &mut buf).expect("receives");
        assert_eq!(got, message);
        assert_eq!(fds.len(), 3);
        assert_eq!(
            fds_referencing(&watched),
            before + 3,
            "an accepted frame owns its descriptors"
        );
    }

    #[test]
    fn bad_magic_version_kind_and_trailing_bytes_are_refused() {
        let good = encode_window_ipc(&WindowIpc::Closed(7)).expect("encodes");
        assert_eq!(good.len(), WINDOW_IPC_HEADER_LEN + 8);

        let mut bad = good.clone();
        bad[0..4].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        assert_eq!(
            decode_window_ipc(&bad),
            Err(WindowIpcError::BadMagic {
                got: 0xDEAD_BEEF,
                expected: WINDOW_IPC_MAGIC,
            })
        );

        let mut bad = good.clone();
        bad[4..6].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(
            decode_window_ipc(&bad),
            Err(WindowIpcError::BadVersion {
                got: 2,
                expected: WINDOW_IPC_VERSION,
            })
        );

        for kind in [0u8, KIND_LAYER_GONE + 1, 0xFF] {
            let mut bad = good.clone();
            bad[6] = kind;
            assert_eq!(
                decode_window_ipc(&bad),
                Err(WindowIpcError::UnknownKind { kind }),
                "kind {kind}"
            );
        }

        // Flags and reserved bytes are the wire's promise that a later version
        // can define them; a value this build would ignore is not free.
        let mut bad = good.clone();
        bad[7] = 1;
        assert!(
            matches!(
                decode_window_ipc(&bad),
                Err(WindowIpcError::ReservedField { .. })
            ),
            "header flags are reserved"
        );
        let mut bad = good.clone();
        bad[12] = 1;
        assert!(
            matches!(
                decode_window_ipc(&bad),
                Err(WindowIpcError::ReservedField { .. })
            ),
            "header padding is reserved"
        );

        // A declared body longer than the datagram, and more bytes than the
        // header declared. Both are the sender's framing, not a short message.
        let mut bad = good.clone();
        bad[8..12].copy_from_slice(&9u32.to_le_bytes());
        assert_eq!(
            decode_window_ipc(&bad),
            Err(WindowIpcError::TruncatedBody {
                declared: 9,
                got: 8,
            })
        );

        let mut bad = good.clone();
        bad.push(0xAA);
        assert_eq!(
            decode_window_ipc(&bad),
            Err(WindowIpcError::TrailingBytes { extra: 1 })
        );

        assert_eq!(
            decode_window_ipc(&good[..WINDOW_IPC_HEADER_LEN - 1]),
            Err(WindowIpcError::TruncatedHeader {
                need: WINDOW_IPC_HEADER_LEN,
                got: WINDOW_IPC_HEADER_LEN - 1,
            })
        );

        // The body length frames exactly one message, so a body the wrong size
        // for its kind is refused rather than read past.
        let mut bad = good.clone();
        bad[8..12].copy_from_slice(&0u32.to_le_bytes());
        bad.truncate(WINDOW_IPC_HEADER_LEN);
        assert_eq!(
            decode_window_ipc(&bad),
            Err(WindowIpcError::BadBodyLength {
                kind: "closed",
                expected: 8,
                got: 0,
            })
        );

        // The untouched message still decodes: refusals above are about one
        // field each, not about the message shape.
        assert_eq!(
            decode_window_ipc(&good).expect("decodes"),
            WindowIpc::Closed(7)
        );
    }

    #[test]
    fn request_cancel_and_ack_carry_no_fds() {
        let (sender, receiver) = seqpacket_pair();
        let mut buf = vec![0u8; MAX_WINDOW_IPC];

        let messages = [
            WindowIpc::BufferRequest(7),
            WindowIpc::BufferCancel(7),
            WindowIpc::BufferAck { window: 7, seq: 3 },
            WindowIpc::LayerStream {
                window: 7,
                pid: 4_242,
                format: layer_format(),
            },
            WindowIpc::LayerGone { window: 7 },
        ];

        for message in &messages {
            let bytes = encode_window_ipc(message).expect("encodes");
            assert_eq!(decode_window_ipc(&bytes).expect("decodes"), *message);

            send_window_ipc(&sender, message, &[]).expect("sends with no fds");
            let (got, fds) = recv_window_ipc(&receiver, &mut buf).expect("receives");
            assert_eq!(got, *message);
            assert!(fds.is_empty(), "{message:?} carries no file descriptors");

            // An fd attached to a message that defines none is refused by the
            // sender and by the receiver.
            let one = pipes(1);
            let err = send_window_ipc(&sender, message, &raw(&one))
                .expect_err("this message defines no fds");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

            send_raw(&sender, &bytes, &raw(&one));
            let err = recv_window_ipc(&receiver, &mut buf).expect_err("no fds allowed");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn an_empty_datagram_is_a_malformed_message_not_eof() {
        let (sender, receiver) = seqpacket_pair();
        let mut buf = vec![0u8; MAX_WINDOW_IPC];

        sender.send(&[]).expect("a zero-length datagram");
        let error =
            recv_window_ipc(&receiver, &mut buf).expect_err("an empty message has no header");
        assert_eq!(
            error.kind(),
            io::ErrorKind::InvalidData,
            "a live peer's empty message is malformed, not a disconnect"
        );
        assert_eq!(
            typed(&error),
            &WindowIpcError::TruncatedHeader {
                need: WINDOW_IPC_HEADER_LEN,
                got: 0,
            }
        );

        // The peer is alive and its next message still arrives: the empty
        // datagram was consumed, not an EOF.
        send_window_ipc(&sender, &WindowIpc::Closed(7), &[]).expect("sends");
        let (message, fds) =
            recv_window_ipc(&receiver, &mut buf).expect("the next message arrives");
        assert_eq!(message, WindowIpc::Closed(7));
        assert!(fds.is_empty());
    }

    #[test]
    fn a_half_closed_peer_is_eof_not_a_malformed_message() {
        let (sender, receiver) = seqpacket_pair();
        let mut buf = vec![0u8; MAX_WINDOW_IPC];

        // A shutdown of the write half leaves poll reporting only POLLIN; only
        // the sticky zero distinguishes it from a consumed empty datagram.
        nix::sys::socket::shutdown(sender.as_raw_fd(), nix::sys::socket::Shutdown::Write)
            .expect("shut down the sender's write half");

        let error = recv_window_ipc(&receiver, &mut buf).expect_err("the peer is gone");
        assert_eq!(
            error.kind(),
            io::ErrorKind::UnexpectedEof,
            "a half-close is a disconnect, not a message to retry"
        );

        // And it stays EOF: a second read does not turn into an empty message.
        let error = recv_window_ipc(&receiver, &mut buf).expect_err("still gone");
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn a_frame_with_no_planes_or_too_many_is_refused() {
        let mut no_planes = frame();
        no_planes.planes.clear();
        assert_eq!(
            encode_window_ipc(&WindowIpc::BufferFrame(no_planes)),
            Err(WindowIpcError::NoPlanes),
            "a frame with no planes carries no picture"
        );

        let mut many = frame();
        many.planes = (0..MAX_WINDOW_IPC_PLANES as u32 + 1)
            .map(|i| BufferPlane {
                offset: i * 4_096,
                stride: 64,
            })
            .collect();
        assert_eq!(
            encode_window_ipc(&WindowIpc::BufferFrame(many)),
            Err(WindowIpcError::TooManyPlanes {
                declared: MAX_WINDOW_IPC_PLANES + 1,
                max: MAX_WINDOW_IPC_PLANES,
            })
        );

        // The decode side refuses a count past the limit too, before it reads
        // plane records for a frame no bind can use.
        let mut bytes = encode_window_ipc(&WindowIpc::BufferFrame(frame())).expect("encodes");
        bytes[WINDOW_IPC_HEADER_LEN + 32] = 9;
        bytes[WINDOW_IPC_HEADER_LEN + 33] = 0;
        assert_eq!(
            decode_window_ipc(&bytes),
            Err(WindowIpcError::TooManyPlanes {
                declared: 9,
                max: MAX_WINDOW_IPC_PLANES,
            })
        );
    }

    #[test]
    fn a_window_id_of_zero_is_refused() {
        for message in [
            WindowIpc::Opened(window(0)),
            WindowIpc::Changed(window(0)),
            WindowIpc::Closed(0),
            WindowIpc::Primary(Some(0)),
            WindowIpc::BufferRequest(0),
            WindowIpc::BufferCancel(0),
            WindowIpc::BufferFrame(BufferFrame {
                window: 0,
                ..frame()
            }),
            WindowIpc::BufferAck { window: 0, seq: 1 },
            WindowIpc::LayerStream {
                window: 0,
                pid: 9,
                format: layer_format(),
            },
            WindowIpc::LayerGone { window: 0 },
        ] {
            assert_eq!(
                encode_window_ipc(&message),
                Err(WindowIpcError::ZeroWindowId),
                "{message:?}"
            );
        }

        // And on the way in: window 0 names nothing, so a datagram that carries
        // it is refused rather than attached to no window.
        let mut bytes = encode_window_ipc(&WindowIpc::Closed(7)).expect("encodes");
        bytes[WINDOW_IPC_HEADER_LEN..].copy_from_slice(&0u64.to_le_bytes());
        assert_eq!(decode_window_ipc(&bytes), Err(WindowIpcError::ZeroWindowId));

        assert!(encode_window_ipc(&WindowIpc::Primary(None)).is_ok());
    }

    /// The layer messages: a pid and the layer's picture beside a window id,
    /// at the documented offsets, with no descriptors. The pid is capture
    /// transport, so it is its own field rather than part of the catalog
    /// record.
    #[test]
    fn layer_messages_round_trip_and_name_their_bodies() {
        let stream = WindowIpc::LayerStream {
            window: 7,
            pid: 4_242,
            format: layer_format(),
        };
        let gone = WindowIpc::LayerGone { window: 7 };

        let bytes = encode_window_ipc(&stream).expect("encodes");
        assert_eq!(
            bytes.len(),
            WINDOW_IPC_HEADER_LEN + LAYER_STREAM_BODY_LEN,
            "window, pid, then the layer's picture"
        );
        assert_eq!(bytes[6], KIND_LAYER_STREAM);
        let body = &bytes[WINDOW_IPC_HEADER_LEN..];
        assert_eq!(body.len(), 28, "the documented body width");
        assert_eq!(&body[0..8], &7u64.to_le_bytes(), "window at offset 0");
        assert_eq!(&body[8..12], &4_242u32.to_le_bytes(), "pid at offset 8");
        assert_eq!(stream.fd_count(), 0, "a layer message carries no fds");
        assert_eq!(decode_window_ipc(&bytes).expect("decodes"), stream);

        let bytes = encode_window_ipc(&gone).expect("encodes");
        assert_eq!(bytes.len(), WINDOW_IPC_HEADER_LEN + 8, "window u64");
        assert_eq!(bytes[6], KIND_LAYER_GONE);
        assert_eq!(&bytes[WINDOW_IPC_HEADER_LEN..], &7u64.to_le_bytes());
        assert_eq!(gone.fd_count(), 0);
        assert_eq!(decode_window_ipc(&bytes).expect("decodes"), gone);

        // The first kind this build does not define is still refused, so a
        // later version cannot hand this one a message it would misread.
        let mut unknown = encode_window_ipc(&gone).expect("encodes");
        unknown[6] = KIND_LAYER_GONE + 1;
        assert_eq!(
            decode_window_ipc(&unknown),
            Err(WindowIpcError::UnknownKind { kind: 11 })
        );

        // A body the wrong width is refused in the decoder, not padded or
        // read past: an eight-byte body is a `LayerGone`, not a `LayerStream`
        // missing its picture.
        let mut short = encode_window_ipc(&stream).expect("encodes");
        short.truncate(short.len() - 20);
        short[8..12].copy_from_slice(&8u32.to_le_bytes());
        assert_eq!(
            decode_window_ipc(&short),
            Err(WindowIpcError::BadBodyLength {
                kind: "layer stream",
                expected: 28,
                got: 8,
            })
        );

        // Over a real socket, with the message boundary intact.
        let (sender, receiver) = seqpacket_pair();
        send_window_ipc(&sender, &stream, &[]).expect("sends");
        let mut buf = vec![0u8; MAX_WINDOW_IPC];
        let (got, fds) = recv_window_ipc(&receiver, &mut buf).expect("receives");
        assert_eq!(got, stream);
        assert!(fds.is_empty());
    }

    /// A layer binding names the picture its encoder produces: codec, size,
    /// rate, component depth and chroma all travel, at their documented
    /// offsets. A body without them is refused rather than read as a binding
    /// whose picture is unknown.
    #[test]
    fn a_layer_stream_carries_the_format() {
        let format = LayerFormat {
            codec_id: crate::v4::codec::CODEC_ID_H265,
            width: 1280,
            height: 720,
            fps: 30,
            bit_depth: 10,
            chroma: 1,
        };
        let stream = WindowIpc::LayerStream {
            window: 7,
            pid: 4_242,
            format,
        };
        let bytes = encode_window_ipc(&stream).expect("encodes");
        assert_eq!(bytes.len(), WINDOW_IPC_HEADER_LEN + 28);
        let body = &bytes[WINDOW_IPC_HEADER_LEN..];
        assert_eq!(&body[0..8], &7u64.to_le_bytes(), "window");
        assert_eq!(&body[8..12], &4_242u32.to_le_bytes(), "pid");
        assert_eq!(&body[12..14], &2u16.to_le_bytes(), "codec id");
        assert_eq!(&body[14..16], &[0, 0], "reserved is zero");
        assert_eq!(&body[16..20], &1280u32.to_le_bytes(), "width");
        assert_eq!(&body[20..24], &720u32.to_le_bytes(), "height");
        assert_eq!(&body[24..26], &30u16.to_le_bytes(), "fps");
        assert_eq!(body[26], 10, "bit depth");
        assert_eq!(body[27], 1, "chroma");
        assert_eq!(decode_window_ipc(&bytes).expect("decodes"), stream);

        // A body that stops after the pid is refused, not filled in with a
        // guessed picture.
        let mut short = bytes.clone();
        short.truncate(WINDOW_IPC_HEADER_LEN + 12);
        short[8..12].copy_from_slice(&12u32.to_le_bytes());
        assert_eq!(
            decode_window_ipc(&short),
            Err(WindowIpcError::BadBodyLength {
                kind: "layer stream",
                expected: 28,
                got: 12,
            })
        );

        // The reserved word is refused when set.
        let mut reserved = bytes.clone();
        reserved[WINDOW_IPC_HEADER_LEN + 14] = 1;
        assert!(matches!(
            decode_window_ipc(&reserved),
            Err(WindowIpcError::ReservedField {
                field: "layer stream reserved",
                ..
            })
        ));

        // A binding must name a codec and an extent: zero in any of them is a
        // picture nothing can decode, refused by both directions.
        for (codec_id, width, height, field) in [
            (0u16, 1920u32, 1080u32, "codec id"),
            (2, 0, 1080, "width"),
            (2, 1920, 0, "height"),
        ] {
            let bad = WindowIpc::LayerStream {
                window: 7,
                pid: 4_242,
                format: LayerFormat {
                    codec_id,
                    width,
                    height,
                    fps: 30,
                    bit_depth: 8,
                    chroma: 0,
                },
            };
            assert_eq!(
                encode_window_ipc(&bad),
                Err(WindowIpcError::ZeroLayerField { field }),
                "the sender refuses {field} 0"
            );

            let mut datagram = bytes.clone();
            datagram[WINDOW_IPC_HEADER_LEN + 12..WINDOW_IPC_HEADER_LEN + 14]
                .copy_from_slice(&codec_id.to_le_bytes());
            datagram[WINDOW_IPC_HEADER_LEN + 16..WINDOW_IPC_HEADER_LEN + 20]
                .copy_from_slice(&width.to_le_bytes());
            datagram[WINDOW_IPC_HEADER_LEN + 20..WINDOW_IPC_HEADER_LEN + 24]
                .copy_from_slice(&height.to_le_bytes());
            assert_eq!(
                decode_window_ipc(&datagram),
                Err(WindowIpcError::ZeroLayerField { field }),
                "the receiver refuses {field} 0"
            );
        }
    }

    #[test]
    fn the_header_layout_is_the_documented_one() {
        let bytes = encode_window_ipc(&WindowIpc::Closed(7)).expect("encodes");
        assert_eq!(
            &bytes[..WINDOW_IPC_HEADER_LEN],
            &[
                0x31,
                0x57,
                0x34,
                0x4E, // magic "N4W1", little-endian
                0x01,
                0x00,        // version 1
                KIND_CLOSED, // kind
                0x00,        // flags, reserved
                0x08,
                0x00,
                0x00,
                0x00, // body length: one window id
                0x00,
                0x00,
                0x00,
                0x00, // reserved
            ],
            "every field is at the offset the plan documents"
        );
    }

    #[test]
    fn a_truncated_datagram_closes_the_descriptors_it_delivered() {
        let (sender, receiver) = seqpacket_pair();
        let message = WindowIpc::BufferFrame(frame());
        let bytes = encode_window_ipc(&message).expect("encodes");
        assert!(bytes.len() > 32, "the datagram has to outgrow the buffer");
        let fds = pipes(3);
        send_window_ipc(&sender, &message, &raw(&fds)).expect("sends");

        let watched = inodes(&fds);
        let before = fds_referencing(&watched);
        let mut small = [0u8; 32];
        let error = recv_window_ipc(&receiver, &mut small).expect_err("32 bytes cuts the frame");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            typed(&error),
            &WindowIpcError::DatagramTruncated { buffer: 32 }
        );
        assert_eq!(
            fds_referencing(&watched),
            before,
            "a cut datagram still delivered its three descriptors; they must be closed"
        );
    }

    #[test]
    fn truncated_ancillary_data_closes_the_descriptors_it_delivered() {
        let (sender, receiver) = seqpacket_pair();
        let bytes = encode_window_ipc(&WindowIpc::BufferFrame(frame())).expect("encodes");
        // More descriptors than the ancillary buffer holds. The kernel installs
        // the ones that fit and reports the cut, so those descriptors are this
        // process's to close even though no message is ever decoded.
        let many = pipes(30);
        let watched = inodes(&many);
        send_raw(&sender, &bytes, &raw(&many));

        let before = fds_referencing(&watched);
        let mut buf = vec![0u8; MAX_WINDOW_IPC];
        let error = recv_window_ipc(&receiver, &mut buf).expect_err("control data overflows");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        match typed(&error) {
            WindowIpcError::AncillaryTruncated { fds } => assert!(
                *fds > 0,
                "the kernel installed the descriptors that fit, so the refusal has some to close"
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            fds_referencing(&watched),
            before,
            "every installed descriptor was closed"
        );
    }

    #[test]
    fn a_credential_carrying_datagram_still_round_trips() {
        let (sender, receiver) = seqpacket_pair();
        nix::sys::socket::setsockopt(&receiver, nix::sys::socket::sockopt::PassCred, &true)
            .expect("SO_PASSCRED on the receiving socket");

        let message = WindowIpc::BufferFrame(frame());
        let fds = pipes(3);
        send_window_ipc(&sender, &message, &raw(&fds)).expect("sends");

        let before = fds_referencing(&inodes(&fds));
        let mut buf = vec![0u8; MAX_WINDOW_IPC];
        let (got, received) = recv_window_ipc(&receiver, &mut buf)
            .expect("a credential beside the descriptors is not a refusal");
        assert_eq!(got, message);
        assert_eq!(
            received.len(),
            3,
            "the frame's descriptors, not the credentials"
        );
        assert_eq!(
            fds_referencing(&inodes(&fds)),
            before + 3,
            "the accepted descriptors are owned"
        );
    }

    #[test]
    fn a_frame_with_zero_width_is_refused() {
        let mut bad = frame();
        bad.width = 0;
        assert_eq!(
            encode_window_ipc(&WindowIpc::BufferFrame(bad)),
            Err(WindowIpcError::ZeroFrameField { field: "width" })
        );

        // The decode side is the wire's authority, so it refuses too.
        let mut bytes = encode_window_ipc(&WindowIpc::BufferFrame(frame())).expect("encodes");
        let at = WINDOW_IPC_HEADER_LEN + 12;
        bytes[at..at + 4].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            decode_window_ipc(&bytes),
            Err(WindowIpcError::ZeroFrameField { field: "width" })
        );
    }

    #[test]
    fn a_frame_with_zero_height_is_refused() {
        let mut bad = frame();
        bad.height = 0;
        assert_eq!(
            encode_window_ipc(&WindowIpc::BufferFrame(bad)),
            Err(WindowIpcError::ZeroFrameField { field: "height" })
        );

        let mut bytes = encode_window_ipc(&WindowIpc::BufferFrame(frame())).expect("encodes");
        let at = WINDOW_IPC_HEADER_LEN + 16;
        bytes[at..at + 4].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            decode_window_ipc(&bytes),
            Err(WindowIpcError::ZeroFrameField { field: "height" })
        );
    }

    #[test]
    fn a_frame_with_zero_stride_is_refused() {
        let mut bad = frame();
        bad.planes[0].stride = 0;
        assert_eq!(
            encode_window_ipc(&WindowIpc::BufferFrame(bad)),
            Err(WindowIpcError::ZeroFrameField { field: "stride" })
        );

        // The second plane's stride, at the end of the last plane record.
        let mut bytes = encode_window_ipc(&WindowIpc::BufferFrame(frame())).expect("encodes");
        bytes.truncate(bytes.len() - 4);
        bytes.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            decode_window_ipc(&bytes),
            Err(WindowIpcError::ZeroFrameField { field: "stride" })
        );
    }

    #[test]
    fn a_frame_with_an_oversized_width_is_refused() {
        let mut bad = frame();
        bad.width = MAX_WINDOW_IPC_DIMENSION + 1;
        assert_eq!(
            encode_window_ipc(&WindowIpc::BufferFrame(bad)),
            Err(WindowIpcError::FrameFieldTooLarge {
                field: "width",
                value: MAX_WINDOW_IPC_DIMENSION + 1,
                max: MAX_WINDOW_IPC_DIMENSION,
            })
        );

        let mut bytes = encode_window_ipc(&WindowIpc::BufferFrame(frame())).expect("encodes");
        let at = WINDOW_IPC_HEADER_LEN + 12;
        bytes[at..at + 4].copy_from_slice(&(MAX_WINDOW_IPC_DIMENSION + 1).to_le_bytes());
        assert_eq!(
            decode_window_ipc(&bytes),
            Err(WindowIpcError::FrameFieldTooLarge {
                field: "width",
                value: MAX_WINDOW_IPC_DIMENSION + 1,
                max: MAX_WINDOW_IPC_DIMENSION,
            })
        );

        // Exactly the ceiling is a legal dimension.
        let mut at_limit = frame();
        at_limit.width = MAX_WINDOW_IPC_DIMENSION;
        assert!(encode_window_ipc(&WindowIpc::BufferFrame(at_limit)).is_ok());
    }

    #[test]
    fn a_frame_with_an_oversized_height_is_refused() {
        let mut bad = frame();
        bad.height = MAX_WINDOW_IPC_DIMENSION + 1;
        assert_eq!(
            encode_window_ipc(&WindowIpc::BufferFrame(bad)),
            Err(WindowIpcError::FrameFieldTooLarge {
                field: "height",
                value: MAX_WINDOW_IPC_DIMENSION + 1,
                max: MAX_WINDOW_IPC_DIMENSION,
            })
        );

        let mut bytes = encode_window_ipc(&WindowIpc::BufferFrame(frame())).expect("encodes");
        let at = WINDOW_IPC_HEADER_LEN + 16;
        bytes[at..at + 4].copy_from_slice(&(MAX_WINDOW_IPC_DIMENSION + 1).to_le_bytes());
        assert_eq!(
            decode_window_ipc(&bytes),
            Err(WindowIpcError::FrameFieldTooLarge {
                field: "height",
                value: MAX_WINDOW_IPC_DIMENSION + 1,
                max: MAX_WINDOW_IPC_DIMENSION,
            })
        );
    }

    #[test]
    fn a_message_past_the_datagram_ceiling_is_refused() {
        // A title long enough that the record, and so the datagram, passes the
        // 64 KiB ceiling; it still fits one `WindowInfo` TLV value, so the
        // refusal is the ceiling and not the text limit.
        let huge = WindowInfo {
            title: "x".repeat(MAX_WINDOW_IPC_BODY),
            app_id: None,
            ..window(5)
        };
        match encode_window_ipc(&WindowIpc::Opened(huge)) {
            Err(WindowIpcError::MessageTooLarge { len, max }) => {
                assert!(len > MAX_WINDOW_IPC, "{len} is past the ceiling");
                assert_eq!(max, MAX_WINDOW_IPC);
            }
            other => panic!("{other:?}"),
        }

        // And on the way in, before any field is read.
        let oversized = vec![0u8; MAX_WINDOW_IPC + 1];
        assert_eq!(
            decode_window_ipc(&oversized),
            Err(WindowIpcError::MessageTooLarge {
                len: MAX_WINDOW_IPC + 1,
                max: MAX_WINDOW_IPC,
            })
        );
    }

    #[test]
    fn an_undefined_control_message_is_refused() {
        // A control buffer built by hand: the kernel will not deliver a type
        // this build does not know, and the walk must refuse it rather than
        // skip past it.
        let space = unsafe { libc::CMSG_SPACE(0) as usize };
        let mut words = vec![0u64; space.div_ceil(core::mem::size_of::<u64>())];
        let mhdr = libc::msghdr {
            msg_name: std::ptr::null_mut(),
            msg_namelen: 0,
            msg_iov: std::ptr::null_mut(),
            msg_iovlen: 0,
            msg_control: words.as_mut_ptr().cast(),
            msg_controllen: space,
            msg_flags: 0,
        };
        // SAFETY: `words` holds exactly the space `CMSG_SPACE(0)` names.
        let header = unsafe { libc::CMSG_FIRSTHDR(&mhdr) };
        assert!(!header.is_null());
        // SAFETY: `header` points at the buffer's first header.
        unsafe {
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = 0x7F;
            (*header).cmsg_len = libc::CMSG_LEN(0) as usize;
        }

        match ancillary_fds(&mhdr) {
            Err(WindowIpcError::UnknownAncillary { level, kind }) => {
                assert_eq!(level, libc::SOL_SOCKET);
                assert_eq!(kind, 0x7F);
            }
            other => panic!("{other:?}"),
        }
    }
}
