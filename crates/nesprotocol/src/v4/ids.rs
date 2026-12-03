//! What v4 names things by.
//!
//! Aliases rather than newtypes: the session layer keys maps by these and
//! passes them to the compositor, and a newtype would be converted at every
//! boundary for no gain. The widths are the wire's, chosen so a header never
//! needs a varint.

/// A window on the host, stable for the session.
///
/// Never a raw pointer and never reused within a session: a client subscribes
/// to an ID and keeps the picture it last saw, so a reused ID would silently
/// change what it is looking at.
pub type WindowId = u64;

/// One connected client.
pub type ClientId = u64;

/// One media stream: a window's video, or one encoded audio mix.
///
/// Sixteen bits because it rides in every media datagram header, at packet
/// rates where four more bytes of addressing is real overhead.
pub type StreamId = u16;

/// One host-side encode session: a `(client, window, codec, profile)` instance.
///
/// Named on the wire so a client can tell two of its own windows apart when
/// they arrive on the same connection.
pub type SessionId = u64;

/// The wire version this build speaks, negotiated once in the handshake.
///
/// A version bump is for a change that makes old fields mean something else.
/// New message types, codecs, FEC schemes and speaker layouts are new IDs
/// instead, so they do not need one.
pub const WIRE_VERSION: u16 = 1;
