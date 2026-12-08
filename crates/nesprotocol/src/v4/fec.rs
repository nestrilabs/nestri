//! Reed-Solomon FEC for one video frame's packets.
//!
//! # Group shape
//!
//! A frame is cut into `K` data packets. The sender asks for `R` repair
//! packets; together they are one FEC group and travel with the frame's group
//! id so the receiver can put them back together in any arrival order.
//! `K + R` may not exceed 256, the order of the GF(2^8) field the scheme codes
//! over. `R = 0` is the normal case on a clean path and does no codec work at
//! all: no repair packets are produced, so nothing is sent.
//!
//! A frame too large for one group is cut into several independent groups.
//! Every group has its own `K`/`R` and its own `group_index`, and all groups
//! of one frame share `group_count` and `frame_seq`; a loss in one group does
//! not affect another.
//!
//! # Short packets
//!
//! Packets in a frame are not all the same size — the last one usually is
//! not — while Reed-Solomon needs equal-length shards. Each shard is therefore
//! padded to the frame's largest packet. Padding alone cannot say where a
//! recovered shard's payload ended, and trimming trailing zero bytes would
//! corrupt a payload that legitimately ends in zeros, so every shard carries
//! its own payload length in the first four bytes (little-endian `u32`):
//!
//! ```text
//! [payload length u32 LE] [payload] [zero padding to the group's shard size]
//! ```
//!
//! A repair packet is the codec's output over those padded shards and has the
//! full shard size, including the prefix. The sender's packetiser must reserve
//! the media header, its extension area and [`FEC_PREFIX_LEN`], or every repair
//! datagram will be over the path MTU and dropped under the loss it exists for:
//!
//! ```text
//! payload_max = MTU - MEDIA_HEADER_LEN - ext_len - FEC_PREFIX_LEN
//! ```
//!
//! `MEDIA_HEADER_LEN` is the media layer's fixed 24-byte header and `ext_len`
//! is the extension area the packet carries: 16 bytes for a protected packet
//! (`media::FEC_EXT_LEN`, the FEC TLV header plus its 12-byte value), zero when
//! it carries no extension. Both are public so the packetiser can subtract them;
//! so is the prefix. Leaving the extension out of the subtraction makes every
//! protected datagram over the path MTU by exactly that many bytes.
//!
//! # Repair policy
//!
//! [`repair_packets`] turns one measured report into the `R` for one group. It
//! is a pure function of the data-packet count, the loss fraction and the
//! longest burst; it consults no clock and keeps no state. Zero measured loss
//! and zero burst yield zero repair packets, which is the normal case on a
//! clean path.
//!
//! The data shards handed to [`encode_repair`] and returned by [`recover`] are
//! bare payloads; the prefix is internal to this module. A receiver passes the
//! packets it actually got, and [`recover`] rebuilds the padded form from each
//! packet's own length before decoding.

use reed_solomon_erasure::galois_8::ReedSolomon;
use thiserror::Error;

/// The Reed-Solomon FEC scheme, as named in a stream descriptor.
///
/// A scheme is an ID plus opaque parameters, never an assumption in the
/// framing: a later FEC implementation is a new ID, not a reinterpretation of
/// this one's packets.
pub const FEC_SCHEME_RS: u16 = 1;

/// The largest group GF(2^8) can address: 256 shards in total.
///
/// `data + repair` in one group may not exceed this, and the media layer
/// refuses a FEC extension that claims it does.
pub const MAX_SHARDS: usize = 256;

/// The most repair packets one group may carry.
///
/// A transport ceiling, not a wire limit: the descriptor's `repair_packets`
/// is the negotiated maximum, and the policy no longer asks for more than
/// this however large the measured loss is.
pub const MAX_REPAIR_PACKETS: u16 = 32;

/// Bytes every shard reserves ahead of its payload for the little-endian
/// `u32` payload length.
///
/// Public because the sender's packetiser must subtract it from the MTU. A
/// repair packet is `max(payload) + FEC_PREFIX_LEN` bytes, and a data packet
/// cut to `MTU - MEDIA_HEADER_LEN` would make every repair datagram overflow
/// the path. See the module docs for the exact budget.
pub const FEC_PREFIX_LEN: usize = 4;

/// The FEC parameters carried by a stream descriptor and by each packet's
/// [`FEC_EXT_TAG`](super::media::FEC_EXT_TAG) extension.
///
/// The negotiated `scheme_id` and the maximum `data_packets`/`repair_packets`
/// live there. Per-frame K/R, the group id and the frame's group split travel
/// in the media layer's `FEC_EXT_TAG` extension; that layout belongs to the
/// media layer, and this module does not assume one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FecParams {
    /// Which scheme produced the repair packets; [`FEC_SCHEME_RS`] today.
    pub scheme_id: u16,
    /// `K`: how many data packets the group was cut into.
    pub data_packets: u16,
    /// `R`: how many repair packets were computed. Zero means none were sent.
    pub repair_packets: u16,
    /// Which of this stream's FEC groups the packets belong to; repeated in
    /// each packet's `FEC_EXT_TAG` extension.
    pub group: u32,
    /// How many FEC groups this frame was cut into. At least 1.
    ///
    /// A frame that fits one group carries `group_count = 1`.
    pub group_count: u8,
    /// Which of those groups this packet belongs to. Below `group_count`.
    pub group_index: u8,
}

/// One frame's measured loss, in the form the repair policy consumes.
///
/// The values come from the latest receiver report: `loss_ppm` is the measured
/// loss fraction in parts per million and `burst` is the longest consecutive
/// missing run, in packets, over the same report window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FecInput {
    /// `K`: how many data packets the group carries.
    pub data_packets: u16,
    /// Measured loss, in parts per million (0..=1_000_000).
    pub loss_ppm: u32,
    /// The longest consecutive missing run over the window, in packets.
    pub burst: u16,
}

/// How many repair packets one group of `input.data_packets` should carry.
///
/// Zero measured loss and zero burst mean zero repair packets: a clean path
/// pays neither bytes nor codec work. Otherwise the count is
/// `ceil(K * loss_ppm / 1e6 + burst)`, at least 1, capped by
/// [`MAX_REPAIR_PACKETS`], the descriptor's `ceiling`, and the report window's
/// `budget_cap` (the number of repair packets the 25% byte budget still
/// allows). A cap of zero therefore yields zero even on a lossy path: the
/// budget has no repair bytes left to spend.
///
/// Pure: no clock, no I/O, no global state, so the same measurement always
/// yields the same repair count.
pub fn repair_packets(input: FecInput, ceiling: u16, budget_cap: u16) -> u16 {
    const PPM: u64 = 1_000_000;

    // Unprotected, or a path with nothing measured wrong: no parity at all.
    if input.data_packets == 0 || (input.loss_ppm == 0 && input.burst == 0) {
        return 0;
    }

    // A loss fraction above 100% is not a measurement. Clamping keeps the
    // arithmetic in range and the count no larger than "every packet is lost".
    let loss_ppm = u64::from(input.loss_ppm.min(PPM as u32));
    let numerator = u64::from(input.data_packets) * loss_ppm + u64::from(input.burst) * PPM;
    let repair = numerator
        .div_ceil(PPM)
        .clamp(1, u64::from(MAX_REPAIR_PACKETS));

    repair.min(u64::from(ceiling)).min(u64::from(budget_cap)) as u16
}

/// Why a frame's FEC group could not be encoded or repaired.
///
/// As with [`super::WireError`], every variant names the count or index that
/// was refused. Not exhaustive: a later scheme or a session layer adds its own
/// refusals.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum FecError {
    /// A group with no data packets is not a frame.
    #[error("a FEC group needs at least one data packet")]
    NoDataShards,

    /// `K + R` over the field's 256-shard order.
    #[error("a group of {data} data + {repair} repair packets exceeds the 256-shard limit")]
    TooManyShards { data: usize, repair: usize },

    /// Recovery was asked for a group the sender protected with no parity.
    #[error("recovery needs at least one repair packet, but repair == 0")]
    NoRepairShards,

    /// The caller's slot list does not describe the group it named.
    #[error("group has {expected} shard slots but the caller supplied {got}")]
    ShardCountMismatch { expected: usize, got: usize },

    /// More packets are missing than the parity can reconstruct.
    #[error("{lost} packets are missing; {repair} repair packets can recover at most {repair}")]
    TooManyLost { lost: usize, repair: usize },

    /// A shard is not the group's padded length. Only a malformed or
    /// mis-grouped packet reaches this.
    #[error("shard {index} is {got} bytes; the group's shards are all {expected} bytes")]
    BadShardLength {
        index: usize,
        expected: usize,
        got: usize,
    },

    /// A repair shard shorter than the length prefix cannot be one of ours.
    #[error(
        "shard {index} is {len} bytes, too short to hold the {FEC_PREFIX_LEN}-byte payload length"
    )]
    ShardTooShort { index: usize, len: usize },

    /// A shard's declared payload length reaches past its padding.
    #[error(
        "shard {index} declares a {len}-byte payload but only {capacity} bytes fit before the padding"
    )]
    BadPayloadLength {
        index: usize,
        len: usize,
        capacity: usize,
    },

    /// A payload longer than the length prefix can describe.
    #[error("data packet {index} is {len} bytes; the length prefix is a u32")]
    PayloadTooLong { index: usize, len: usize },

    /// The codec refused a group that passed this module's checks.
    #[error("reed-solomon codec refused the group: {0}")]
    Codec(String),
}

/// Computes `repair` parity packets over `data`.
///
/// The returned packets are bare payloads, all the group's padded shard size.
/// `repair == 0` returns an empty vector without constructing a codec or
/// touching the payloads: zero measured loss means zero repair packets, not a
/// zero-length parity shard.
///
/// The repair packets are returned; the data packets themselves are not
/// modified, because the sender already has their exact bytes.
pub fn encode_repair(data: &[Vec<u8>], repair: u16) -> Result<Vec<Vec<u8>>, FecError> {
    if data.is_empty() {
        return Err(FecError::NoDataShards);
    }
    let repair = repair as usize;
    // Zero parity is the common case, not an error and not codec work.
    if repair == 0 {
        return Ok(Vec::new());
    }
    validate_group(data.len(), repair)?;

    let shard_len = data.iter().map(|payload| payload.len()).max().unwrap_or(0) + FEC_PREFIX_LEN;

    let mut shards = Vec::with_capacity(data.len() + repair);
    for (index, payload) in data.iter().enumerate() {
        shards.push(pad_shard(index, payload, shard_len)?);
    }
    shards.resize(data.len() + repair, vec![0u8; shard_len]);

    let codec = ReedSolomon::new(data.len(), repair).map_err(codec_error)?;
    codec.encode(&mut shards).map_err(codec_error)?;

    Ok(shards.split_off(data.len()))
}

/// Reconstructs missing data packets in one group.
///
/// `shards` has `data + repair` slots. Slot `i < data` holds data packet `i`
/// (its bare payload), and slot `i >= data` holds repair packet `i - data`,
/// both `Some` when that packet arrived and `None` when it was lost. On
/// success every missing data slot is filled and `Ok` reports how many data
/// packets were rebuilt; repair slots that were missing stay `None`.
///
/// `repair == 0` is refused: a caller that has no parity has nothing to
/// recover with, and silently returning zero would hide a group that will
/// never complete.
pub fn recover(shards: &mut [Option<Vec<u8>>], data: u16, repair: u16) -> Result<usize, FecError> {
    let data = data as usize;
    let repair = repair as usize;
    if data == 0 {
        return Err(FecError::NoDataShards);
    }
    if repair == 0 {
        return Err(FecError::NoRepairShards);
    }
    validate_group(data, repair)?;

    let total = data + repair;
    if shards.len() != total {
        return Err(FecError::ShardCountMismatch {
            expected: total,
            got: shards.len(),
        });
    }

    let mut missing = 0usize;
    let mut missing_data = 0usize;
    for (index, slot) in shards.iter().enumerate() {
        if slot.is_none() {
            missing += 1;
            if index < data {
                missing_data += 1;
            }
        }
    }
    // Missing repair packets do not need reconstruction: every data packet is
    // already here. Returning before group_shard_len skips a pointless copy
    // and codec setup.
    if missing_data == 0 {
        return Ok(0);
    }
    if missing > repair {
        return Err(FecError::TooManyLost {
            lost: missing,
            repair,
        });
    }

    let shard_len = group_shard_len(shards, data)?;

    // Decode into a scratch group so a codec refusal cannot leave the
    // caller's received packets padded or half-rewritten.
    let mut working: Vec<Option<Vec<u8>>> = Vec::with_capacity(total);
    for (index, slot) in shards.iter().enumerate() {
        match (slot, index < data) {
            (Some(payload), true) => {
                let padded_len = payload.len() + FEC_PREFIX_LEN;
                if padded_len > shard_len {
                    return Err(FecError::BadShardLength {
                        index,
                        expected: shard_len,
                        got: padded_len,
                    });
                }
                working.push(Some(pad_shard(index, payload, shard_len)?));
            }
            (Some(repair_packet), false) => working.push(Some(repair_packet.clone())),
            (None, _) => working.push(None),
        }
    }

    let codec = ReedSolomon::new(data, repair).map_err(codec_error)?;
    codec
        .reconstruct_data(working.as_mut_slice())
        .map_err(codec_error)?;

    let capacity = shard_len - FEC_PREFIX_LEN;
    let mut rebuilt = Vec::with_capacity(data);
    for (index, slot) in working.iter_mut().take(data).enumerate() {
        let padded = slot.take().ok_or(FecError::TooManyLost {
            lost: missing,
            repair,
        })?;
        let prefix: [u8; FEC_PREFIX_LEN] = padded[..FEC_PREFIX_LEN]
            .try_into()
            .expect("a checked shard holds the length prefix");
        let len = u32::from_le_bytes(prefix) as usize;
        if len > capacity {
            return Err(FecError::BadPayloadLength {
                index,
                len,
                capacity,
            });
        }
        rebuilt.push(padded[FEC_PREFIX_LEN..FEC_PREFIX_LEN + len].to_vec());
    }

    for (index, payload) in rebuilt.into_iter().enumerate() {
        shards[index] = Some(payload);
    }
    Ok(missing_data)
}

/// Refuses group sizes the field cannot address.
fn validate_group(data: usize, repair: usize) -> Result<(), FecError> {
    if data == 0 {
        return Err(FecError::NoDataShards);
    }
    if data + repair > MAX_SHARDS {
        return Err(FecError::TooManyShards { data, repair });
    }
    Ok(())
}

/// Builds one padded shard: length prefix, payload, then zero padding.
fn pad_shard(index: usize, payload: &[u8], shard_len: usize) -> Result<Vec<u8>, FecError> {
    let len = u32::try_from(payload.len()).map_err(|_| FecError::PayloadTooLong {
        index,
        len: payload.len(),
    })?;
    debug_assert!(FEC_PREFIX_LEN + payload.len() <= shard_len);

    let mut shard = vec![0u8; shard_len];
    shard[..FEC_PREFIX_LEN].copy_from_slice(&len.to_le_bytes());
    shard[FEC_PREFIX_LEN..FEC_PREFIX_LEN + payload.len()].copy_from_slice(payload);
    Ok(shard)
}

/// The padded length every shard in the group must have.
///
/// A repair packet is authoritative: it was produced at the group's shard
/// length. The fallback (the largest received data packet) only serves a group
/// with no missing data packet, which `recover` returns from before
/// reconstruction, so the fallback never affects reconstruction. It stays as a
/// defensive bound rather than a panic path.
fn group_shard_len(shards: &[Option<Vec<u8>>], data: usize) -> Result<usize, FecError> {
    let mut from_repair: Option<(usize, usize)> = None;
    for (index, slot) in shards.iter().enumerate().skip(data) {
        let Some(shard) = slot else { continue };
        if shard.len() < FEC_PREFIX_LEN {
            return Err(FecError::ShardTooShort {
                index,
                len: shard.len(),
            });
        }
        match from_repair {
            Some((_, expected)) if expected != shard.len() => {
                return Err(FecError::BadShardLength {
                    index,
                    expected,
                    got: shard.len(),
                });
            }
            None => from_repair = Some((index, shard.len())),
            _ => {}
        }
    }

    if let Some((_, len)) = from_repair {
        return Ok(len);
    }
    Ok(shards
        .iter()
        .take(data)
        .flatten()
        .map(|payload| payload.len() + FEC_PREFIX_LEN)
        .max()
        .unwrap_or(FEC_PREFIX_LEN))
}

fn codec_error(error: reed_solomon_erasure::Error) -> FecError {
    FecError::Codec(format!("{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payloads(count: usize, len: usize) -> Vec<Vec<u8>> {
        (0..count)
            .map(|packet| {
                (0..len)
                    .map(|byte| ((packet * 31 + byte * 7) % 251) as u8)
                    .collect()
            })
            .collect()
    }

    /// The received side of a group: every data and repair packet present.
    fn received(data: &[Vec<u8>], repair: u16) -> Vec<Option<Vec<u8>>> {
        let repairs = encode_repair(data, repair).expect("encode_repair");
        let mut shards: Vec<Option<Vec<u8>>> = data.iter().cloned().map(Some).collect();
        shards.extend(repairs.into_iter().map(Some));
        shards
    }

    fn assert_data_equal(shards: &[Option<Vec<u8>>], data: &[Vec<u8>]) {
        for (index, original) in data.iter().enumerate() {
            assert_eq!(
                shards[index].as_deref(),
                Some(original.as_slice()),
                "data packet {index} did not come back exactly"
            );
        }
    }

    #[test]
    fn zero_repair_returns_no_repair_packets() {
        let data = payloads(5, 32);
        let repairs = encode_repair(&data, 0).expect("zero repair is not an error");
        assert!(repairs.is_empty(), "zero repair must produce no packets");

        // "No codec work" also means the short-circuit happens before the
        // 256-shard limit: a group that could never be encoded is still a
        // perfectly good zero-parity group to send unprotected.
        let oversized = payloads(300, 1);
        let repairs = encode_repair(&oversized, 0).expect("zero repair short-circuits");
        assert!(repairs.is_empty());
    }

    #[test]
    fn one_lost_data_packet_is_recovered() {
        let data = payloads(4, 24);
        let mut shards = received(&data, 2);
        assert_eq!(shards.len(), 6);

        shards[2] = None;
        let recovered = recover(&mut shards, 4, 2).expect("one loss within parity");
        assert_eq!(recovered, 1);
        assert_data_equal(&shards, &data);
    }

    #[test]
    fn a_burst_of_two_lost_data_packets_is_recovered() {
        let data = payloads(5, 24);
        let mut shards = received(&data, 3);

        shards[1] = None;
        shards[3] = None;
        let recovered = recover(&mut shards, 5, 3).expect("two losses within parity");
        assert_eq!(recovered, 2);
        assert_data_equal(&shards, &data);
    }

    #[test]
    fn short_shards_are_padded_and_restored_exactly() {
        let data = vec![
            Vec::new(),
            vec![0x11],
            b"a payload whose tail is zeros\0\0\0".to_vec(),
            vec![0xA5; 300],
        ];
        let repairs = encode_repair(&data, 2).expect("encode_repair");
        assert_eq!(
            repairs[0].len(),
            data[3].len() + FEC_PREFIX_LEN,
            "repair packets carry the padded shard: longest payload plus the length prefix"
        );

        let mut shards: Vec<Option<Vec<u8>>> = data.iter().cloned().map(Some).collect();
        shards.extend(repairs.into_iter().map(Some));

        // Lose the shortest packet and the longest one: the shard length is
        // known only from the repair packets that arrived.
        shards[0] = None;
        shards[3] = None;
        let recovered = recover(&mut shards, 4, 2).expect("two losses within parity");
        assert_eq!(recovered, 2);
        assert_data_equal(&shards, &data);
        assert_eq!(shards[0], Some(Vec::new()), "an empty packet stays empty");
        assert_eq!(
            shards[2].as_deref(),
            Some(b"a payload whose tail is zeros\0\0\0".as_slice()),
            "trailing zero bytes are payload, not padding"
        );
    }

    #[test]
    fn more_losses_than_repair_packets_fails_without_panicking() {
        let data = payloads(3, 16);
        let mut shards = received(&data, 1);

        shards[0] = None;
        shards[2] = None;
        let error = recover(&mut shards, 3, 1).expect_err("two losses, one repair");
        assert_eq!(error, FecError::TooManyLost { lost: 2, repair: 1 });
        assert!(shards[0].is_none(), "a failed recovery leaves slots alone");
        assert!(shards[2].is_none(), "a failed recovery leaves slots alone");
        assert_eq!(
            shards[1].as_deref(),
            Some(data[1].as_slice()),
            "present packets are untouched by a failed recovery"
        );
    }

    #[test]
    fn missing_repair_packets_alone_recover_nothing() {
        let data = payloads(3, 8);
        let mut shards = received(&data, 2);
        shards[4] = None; // a repair packet, not a data packet

        let before = shards.clone();
        assert_eq!(recover(&mut shards, 3, 2), Ok(0));
        assert_eq!(
            shards, before,
            "nothing to rebuild: every data packet was already present"
        );
    }

    #[test]
    fn malformed_repair_shards_fail_without_mutating_slots() {
        let data = payloads(4, 16);

        // Two repair packets of different lengths: the group's shard size is
        // ambiguous, refused before the codec is built.
        let mut shards = received(&data, 2);
        shards[1] = None; // a missing data packet, so recovery has work to do
        let expected = shards[5].as_ref().unwrap().len();
        shards[5].as_mut().unwrap().push(0);
        let before = shards.clone();

        let error = recover(&mut shards, 4, 2).expect_err("repair lengths disagree");
        assert_eq!(
            error,
            FecError::BadShardLength {
                index: 5,
                expected,
                got: expected + 1,
            }
        );
        assert_eq!(
            shards, before,
            "a failed recovery leaves every slot byte-identical"
        );

        // A repair packet shorter than the prefix cannot be one of ours.
        let mut shards = received(&data, 2);
        shards[1] = None;
        shards[4] = Some(vec![0u8; FEC_PREFIX_LEN - 1]);
        let before = shards.clone();

        let error = recover(&mut shards, 4, 2).expect_err("repair packet under the prefix");
        assert_eq!(
            error,
            FecError::ShardTooShort {
                index: 4,
                len: FEC_PREFIX_LEN - 1,
            }
        );
        assert_eq!(
            shards, before,
            "a failed recovery leaves every slot byte-identical"
        );
    }

    #[test]
    fn a_corrupt_payload_length_fails_without_mutating_slots() {
        let data = vec![vec![0x42u8; 8]];
        let mut shards = received(&data, 1);
        shards[0] = None;

        // The only shard left is the repair packet. For K = 1 it is also the
        // reconstructed data, so a corrupt length prefix reaches the
        // truncation check.
        let capacity = shards[1].as_ref().unwrap().len() - FEC_PREFIX_LEN;
        let declared = (capacity + 1) as u32;
        shards[1].as_mut().unwrap()[..FEC_PREFIX_LEN].copy_from_slice(&declared.to_le_bytes());
        let before = shards.clone();

        let error = recover(&mut shards, 1, 1).expect_err("length past the padding");
        assert_eq!(
            error,
            FecError::BadPayloadLength {
                index: 0,
                len: capacity + 1,
                capacity,
            }
        );
        assert_eq!(
            shards, before,
            "a failed recovery leaves every slot byte-identical"
        );
    }

    #[test]
    fn invalid_group_shapes_are_refused() {
        assert_eq!(encode_repair(&[], 0), Err(FecError::NoDataShards));
        assert_eq!(encode_repair(&[], 1), Err(FecError::NoDataShards));
        assert_eq!(
            encode_repair(&payloads(255, 1), 2),
            Err(FecError::TooManyShards {
                data: 255,
                repair: 2,
            })
        );

        let mut shards: Vec<Option<Vec<u8>>> = vec![None; 3];
        assert_eq!(recover(&mut shards, 3, 0), Err(FecError::NoRepairShards));
        assert_eq!(recover(&mut shards, 0, 1), Err(FecError::NoDataShards));
        assert_eq!(
            recover(&mut shards, 3, 1),
            Err(FecError::ShardCountMismatch {
                expected: 4,
                got: 3,
            })
        );
    }

    fn policy_input(data_packets: u16, loss_ppm: u32, burst: u16) -> FecInput {
        FecInput {
            data_packets,
            loss_ppm,
            burst,
        }
    }

    #[test]
    fn a_clean_path_gets_no_repair_packets() {
        assert_eq!(
            repair_packets(policy_input(1000, 0, 0), 32, 32),
            0,
            "zero loss and zero burst is zero repair"
        );
        // No data packets is no group, whatever the measurement says.
        assert_eq!(repair_packets(policy_input(0, 500_000, 4), 32, 32), 0);
    }

    #[test]
    fn a_small_group_still_gets_one_repair_packet() {
        assert_eq!(
            repair_packets(policy_input(1, 1, 0), 32, 32),
            1,
            "any measured loss protects the smallest group"
        );
        assert_eq!(
            repair_packets(policy_input(10, 50_000, 0), 32, 32),
            1,
            "5% of ten packets rounds up to one"
        );
    }

    #[test]
    fn the_rate_term_rounds_up_exactly_at_the_boundary() {
        // 7 * 142857 / 1e6 = 0.999999, which is still one repair packet.
        assert_eq!(repair_packets(policy_input(7, 142_857, 0), 32, 32), 1);
        // 7 * 142858 / 1e6 = 1.000006, which is two.
        assert_eq!(repair_packets(policy_input(7, 142_858, 0), 32, 32), 2);
    }

    #[test]
    fn a_burst_adds_to_the_rate_term() {
        assert_eq!(
            repair_packets(policy_input(2, 0, 5), 32, 32),
            5,
            "a burst larger than K is carried in full"
        );
        assert_eq!(
            repair_packets(policy_input(100, 10_000, 3), 32, 32),
            4,
            "1% of 100 is one, plus the three-packet burst"
        );
    }

    #[test]
    fn the_twenty_five_percent_ceiling_and_descriptor_caps_bind() {
        let saturated = policy_input(1000, 1_000_000, 0);
        assert_eq!(repair_packets(saturated, 32, 32), 32);
        assert_eq!(repair_packets(saturated, 8, 32), 8, "descriptor ceiling");
        assert_eq!(repair_packets(saturated, 32, 3), 3, "window budget");
        assert_eq!(
            repair_packets(saturated, 0, 32),
            0,
            "a cap of zero protects nothing"
        );
    }

    #[test]
    fn an_absurd_measurement_saturates_instead_of_overflowing() {
        assert_eq!(
            repair_packets(policy_input(u16::MAX, u32::MAX, u16::MAX), 32, 32),
            32,
            "a loss fraction over 100% is clamped, not multiplied out of range"
        );
    }
}
