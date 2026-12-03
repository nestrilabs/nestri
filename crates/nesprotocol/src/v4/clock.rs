//! Clock probes: one nonce and four timestamps, fixed at 40 bytes.
//!
//! A probe is a round trip's four observation points, in the sender's own
//! microsecond clocks:
//!
//! ```text
//! [nonce u64 LE]
//! [client_send_us u64 LE]
//! [host_recv_us u64 LE]
//! [host_send_us u64 LE]
//! [client_recv_us u64 LE]
//! ```
//!
//! The client writes the nonce and `client_send_us`, the host writes
//! `host_recv_us` and `host_send_us`, and the client fills in
//! `client_recv_us` when the probe returns. From the four, each side can bound
//! the one-way delay without assuming the two clocks share an epoch. An
//! unfilled timestamp is zero, which is why zero is legal here: it means "not
//! measured yet", not "at time zero".
//!
//! # Fixed, not TLV
//!
//! The value is exactly [`CLOCK_PROBE_LEN`] bytes with no tag of its own. There
//! are always four timestamps; a probe with fewer is not a shorter probe, it is
//! a different message, so decode refuses any other length rather than reading
//! a prefix. How the value is wrapped in a control message is the message
//! layer's business, not this codec's.
//!
//! Nothing here schedules anything. A probe is sent when a caller asks for one;
//! it is not a timer, and its timestamps are observations, not deadlines.

use super::WireError;

/// The clock probe's fixed size: `nonce(8) + four timestamps(8 each)`.
pub const CLOCK_PROBE_LEN: usize = 40;

/// One clock probe: a nonce and the four points it was observed at.
///
/// All timestamps are microseconds from their writer's own clock. They are
/// compared as differences, never as absolute times shared between peers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ClockProbe {
    /// Chosen by the client, echoed unchanged, so a reply is matched to its
    /// request without trusting either clock.
    pub nonce: u64,
    /// When the client handed the probe to the transport.
    pub client_send_us: u64,
    /// When the host received it.
    pub host_recv_us: u64,
    /// When the host handed the reply to the transport.
    pub host_send_us: u64,
    /// When the client received the reply; zero until it does.
    pub client_recv_us: u64,
}

/// Append one clock probe value.
///
/// Writes exactly [`CLOCK_PROBE_LEN`] little-endian bytes. There is no failure
/// condition: every combination of the five `u64`s is a legal probe, including
/// all zeroes for a probe whose timestamps have not been filled in yet, so the
/// `Result` exists only to match the codec shape the rest of the wire uses.
pub fn encode_clock_probe(out: &mut Vec<u8>, probe: &ClockProbe) -> Result<(), WireError> {
    let start = out.len();
    out.reserve(CLOCK_PROBE_LEN);
    out.extend_from_slice(&probe.nonce.to_le_bytes());
    out.extend_from_slice(&probe.client_send_us.to_le_bytes());
    out.extend_from_slice(&probe.host_recv_us.to_le_bytes());
    out.extend_from_slice(&probe.host_send_us.to_le_bytes());
    out.extend_from_slice(&probe.client_recv_us.to_le_bytes());
    debug_assert_eq!(
        out.len() - start,
        CLOCK_PROBE_LEN,
        "a clock probe is its fixed 40-byte value"
    );
    Ok(())
}

/// Read one clock probe value.
///
/// `buf` is the whole value, not a prefix: exactly [`CLOCK_PROBE_LEN`] bytes.
///
/// # Errors
///
/// [`WireError::BadClockProbeLength`] for any other length, shorter or longer.
/// A long value is refused too, because bytes after the fourth timestamp are
/// not part of a probe this build knows.
pub fn decode_clock_probe(buf: &[u8]) -> Result<ClockProbe, WireError> {
    if buf.len() != CLOCK_PROBE_LEN {
        return Err(WireError::BadClockProbeLength {
            len: buf.len(),
            expected: CLOCK_PROBE_LEN,
        });
    }

    let field = |offset: usize| {
        u64::from_le_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
            buf[offset + 4],
            buf[offset + 5],
            buf[offset + 6],
            buf[offset + 7],
        ])
    };

    Ok(ClockProbe {
        nonce: field(0),
        client_send_us: field(8),
        host_recv_us: field(16),
        host_send_us: field(24),
        client_recv_us: field(32),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_probe() -> ClockProbe {
        ClockProbe {
            nonce: 0x0102_0304_0506_0708,
            client_send_us: 1_700_000_000_000_001,
            host_recv_us: 1_700_000_000_012_345,
            host_send_us: 1_700_000_000_012_999,
            client_recv_us: 1_700_000_000_045_678,
        }
    }

    #[test]
    fn a_clock_probe_round_trips_four_timestamps() {
        let probe = sample_probe();
        let mut bytes = Vec::new();
        encode_clock_probe(&mut bytes, &probe).expect("encodes");

        assert_eq!(bytes.len(), CLOCK_PROBE_LEN);
        assert_eq!(CLOCK_PROBE_LEN, 40, "the probe is a fixed 40-byte value");

        // The layout itself, not just a round trip: nonce then four u64s.
        assert_eq!(&bytes[0..8], &probe.nonce.to_le_bytes());
        assert_eq!(&bytes[8..16], &probe.client_send_us.to_le_bytes());
        assert_eq!(&bytes[16..24], &probe.host_recv_us.to_le_bytes());
        assert_eq!(&bytes[24..32], &probe.host_send_us.to_le_bytes());
        assert_eq!(&bytes[32..40], &probe.client_recv_us.to_le_bytes());

        assert_eq!(decode_clock_probe(&bytes).expect("decodes"), probe);
    }

    #[test]
    fn a_clock_probe_that_is_not_forty_bytes_is_refused() {
        for len in [0usize, 8, 32, 39, 41, 48] {
            assert_eq!(
                decode_clock_probe(&vec![0u8; len]),
                Err(WireError::BadClockProbeLength { len, expected: 40 }),
                "{len} bytes is not a clock probe"
            );
        }
    }
}
