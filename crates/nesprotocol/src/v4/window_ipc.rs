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
//! offset  7  flags u16 LE          reserved: 0
//! offset  9  reserved [u8; 3]      must be 0
//! offset 12  body_len u32 LE       bytes after the header; exactly one datagram
//! ```
//!
//! Sixteen bytes. The named fields sum to thirteen, so three reserved bytes
//! make up the documented sixteen rather than letting each side choose its own
//! padding. They are refused when set, not ignored: a version that later
//! defines them relies on this one having refused them.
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
//! Descriptors received for a refused message are closed by being dropped.
//!
//! # Refusals
//!
//! Bad magic, a version this build does not speak, an undefined kind, nonzero
//! reserved bytes, a body length that disagrees with the datagram (either
//! direction — a short body is not a shorter message, and trailing bytes are a
//! second message nobody framed), a body the wrong size for its kind, window id
//! 0, a frame with no planes or more than [`MAX_WINDOW_IPC_PLANES`], and a
//! descriptor count that is not `plane_count + 1` or `0`.
//!
//! # Buffers
//!
//! [`encode_window_ipc`] refuses a message past [`MAX_WINDOW_IPC`], and
//! [`recv_window_ipc`] reads into the caller's buffer — it allocates nothing
//! but the descriptor list. A caller therefore passes a `MAX_WINDOW_IPC`-byte
//! buffer and a datagram longer than it is refused with `MSG_TRUNC` rather than
//! silently truncated.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixDatagram;

use nix::sys::socket::{ControlMessage, ControlMessageOwned, MsgFlags, recvmsg, sendmsg};
use thiserror::Error;

use super::WireError;
use super::control::{WindowInfo, check_window_id, decode_window_info, window_info_value};
use super::ids::WindowId;

/// `"N4W1"` little-endian: the first four bytes of every datagram.
pub const WINDOW_IPC_MAGIC: u32 = 0x4E34_5731;

/// The window IPC version this build speaks.
///
/// A break in the layout is a new version, not a new kind: an older reader must
/// refuse the whole datagram rather than read a field at the wrong offset.
pub const WINDOW_IPC_VERSION: u16 = 1;

/// The fixed header width: `magic(4) + version(2) + kind(1) + flags(2) +
/// reserved(3) + body_len(4)`.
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

// ── Header offsets ─────────────────────────────────────────────

const OFFSET_MAGIC: usize = 0;
const OFFSET_VERSION: usize = 4;
const OFFSET_KIND: usize = 6;
const OFFSET_FLAGS: usize = 7;
const OFFSET_RESERVED: usize = 9;
const OFFSET_BODY_LEN: usize = 12;

/// `window(8) + seq(4) + width(4) + height(4) + fourcc(4) + modifier(8) +
/// plane_count(2)`.
const FRAME_FIXED_LEN: usize = 34;

/// One plane record: `offset u32, stride u32`.
const PLANE_LEN: usize = 8;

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

    /// A descriptor count that does not match the message.
    #[error("window IPC message needs {expected} file descriptors but {got} were passed")]
    FdCountMismatch { expected: usize, got: usize },

    /// Window id 0 names nothing.
    #[error("window id 0 is not a window")]
    ZeroWindowId,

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
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&[0u8; 3]);
    // The body already fits `MAX_WINDOW_IPC`, so the cast cannot lose bits.
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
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

    let flags = u16::from_le_bytes([bytes[OFFSET_FLAGS], bytes[OFFSET_FLAGS + 1]]);
    if flags != 0 {
        return Err(WindowIpcError::ReservedField {
            field: "flags",
            value: u64::from(flags),
        });
    }
    if let Some(byte) = bytes[OFFSET_RESERVED..OFFSET_BODY_LEN]
        .iter()
        .find(|byte| **byte != 0)
    {
        return Err(WindowIpcError::ReservedField {
            field: "reserved",
            value: u64::from(*byte),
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
    let planes = (0..count)
        .map(|plane| {
            let offset = FRAME_FIXED_LEN + PLANE_LEN * plane;
            BufferPlane {
                offset: u32_at(body, offset),
                stride: u32_at(body, offset + 4),
            }
        })
        .collect();

    Ok(BufferFrame {
        window,
        seq: u32_at(body, 8),
        width: u32_at(body, 12),
        height: u32_at(body, 16),
        fourcc: u32_at(body, 20),
        modifier,
        planes,
    })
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
/// [`io::ErrorKind::InvalidData`] for every codec refusal and for a descriptor
/// count that is not the message's `fd_count`, and whatever the socket reports.
/// Descriptors that arrived for a refused message are closed before returning.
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

    let mut cmsg_space = nix::cmsg_space!([RawFd; MAX_WINDOW_IPC_FDS]);
    let mut iov = [io::IoSliceMut::new(buf)];
    let msg = recvmsg::<()>(
        socket.as_raw_fd(),
        &mut iov,
        Some(cmsg_space.as_mut_slice()),
        MsgFlags::MSG_CMSG_CLOEXEC,
    )
    .map_err(io::Error::from)?;

    if msg.flags.contains(MsgFlags::MSG_TRUNC) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "window IPC datagram is longer than the {}-byte receive buffer",
                buf.len()
            ),
        ));
    }

    let mut fds = Vec::new();
    // `cmsgs` refuses to iterate a truncated control buffer (ENOBUFS), so a
    // sender that attached more descriptors than this wire allows is refused
    // here rather than silently losing the extras.
    for cmsg in msg.cmsgs().map_err(io::Error::from)? {
        if let ControlMessageOwned::ScmRights(received) = cmsg {
            for fd in received {
                // SAFETY: the kernel installed these descriptors in this
                // process for this message and handed sole ownership over.
                fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
            }
        }
    }

    let got = msg.bytes.min(buf.len());
    let message = decode_window_ipc(&buf[..got])
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let expected = message.fd_count();
    if fds.len() != expected {
        // `fds` is dropped here, which closes every descriptor it owns.
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            WindowIpcError::FdCountMismatch {
                expected,
                got: fds.len(),
            },
        ));
    }
    Ok((message, fds))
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

        send_raw(&sender, &bytes, &raw(&pipes(2)));
        let err = recv_window_ipc(&receiver, &mut buf).expect_err("two fds is not three");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        send_raw(&sender, &bytes, &raw(&pipes(4)));
        let err = recv_window_ipc(&receiver, &mut buf).expect_err("four fds is not three");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // The right count arrives intact.
        let right = pipes(3);
        send_window_ipc(&sender, &message, &raw(&right)).expect("sends");
        let (got, fds) = recv_window_ipc(&receiver, &mut buf).expect("receives");
        assert_eq!(got, message);
        assert_eq!(fds.len(), 3);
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

        for kind in [0u8, 9, 0xFF] {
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
        bad[9] = 1;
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
        bad[12..16].copy_from_slice(&9u32.to_le_bytes());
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
        bad[12..16].copy_from_slice(&0u32.to_le_bytes());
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
}
