//! Stable error codes for session-layer refusals.
//!
//! A control `Error` message carries a `u16` code and a human-readable message.
//! The message is for a person; the code is the stable contract a client
//! matches on. These constants live in the wire crate so the host and the
//! client share one definition without either importing the other.
//!
//! The block is `0x0300..=0x03FF`, separate from envelope kinds and TLV tags:
//! an error code is a field value, not a tag.

/// A subscription named a window the catalog does not hold.
pub const UNKNOWN_WINDOW: u16 = 0x0301;

/// A request would change a profile already negotiated for that client.
pub const PROFILE_LOCKED: u16 = 0x0302;

/// A profile has zero width, height or frame rate.
pub const INVALID_PROFILE: u16 = 0x0303;

/// The host has no encoder slot for a new subscription.
pub const ENCODER_BUDGET_EXHAUSTED: u16 = 0x0304;

/// The encoder factory refused a profile or window.
pub const ENCODER_REFUSED: u16 = 0x0305;

/// An existing encode session failed and could not be replaced.
pub const ENCODE_FAILED: u16 = 0x0306;

/// The client's wire version is not the one this build speaks.
pub const UNSUPPORTED_WIRE_VERSION: u16 = 0x0307;

/// A subscription arrived before the client's `Hello` was accepted.
///
/// The handshake is the client core's first message: it establishes the
/// version and the profile a subscription is checked against. A subscribe that
/// races ahead of it names nothing the host has agreed to.
pub const HANDSHAKE_REQUIRED: u16 = 0x0308;

/// A bitrate target of zero names no picture budget.
pub const INVALID_BITRATE: u16 = 0x0309;

/// A control request's envelope decoded but its body did not.
///
/// The peer asked for something in a message shape this build cannot read, so
/// the answer is a typed refusal rather than silence: a client waiting for a
/// `StreamAssigned` that will never come would hang instead of retrying.
pub const MALFORMED_MESSAGE: u16 = 0x030A;

/// A subscription named a window no capture source can supply.
///
/// The window may still be catalogued: a compositor-only build lists every
/// window it knows, but only one with a complete, fenced compositor buffer can
/// be encoded. Refusing at subscribe time, before a session exists, keeps the
/// client from holding a stream that will never start.
pub const CAPTURE_UNAVAILABLE: u16 = 0x030B;

#[cfg(test)]
mod tests {
    use super::*;

    /// The codes are matched numerically by a client, so a collision would make
    /// one refusal indistinguishable from another. Keep them in their block so
    /// a future field block cannot claim the same values.
    #[test]
    fn session_error_codes_are_distinct_and_in_the_session_block() {
        let codes = [
            UNKNOWN_WINDOW,
            PROFILE_LOCKED,
            INVALID_PROFILE,
            ENCODER_BUDGET_EXHAUSTED,
            ENCODER_REFUSED,
            ENCODE_FAILED,
            UNSUPPORTED_WIRE_VERSION,
            HANDSHAKE_REQUIRED,
            INVALID_BITRATE,
            MALFORMED_MESSAGE,
            CAPTURE_UNAVAILABLE,
        ];
        for (index, code) in codes.iter().enumerate() {
            assert!(
                (0x0300..=0x03FF).contains(code),
                "code {code:#06x} is outside the session block"
            );
            for other in &codes[index + 1..] {
                assert_ne!(code, other, "two session errors share a code");
            }
        }
    }
}
