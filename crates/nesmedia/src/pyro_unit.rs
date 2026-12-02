//! A collected PyroWave frame as one unit on the decode channel.
//!
//! A PyroWave frame is not an access unit in the sense the other codecs have:
//! it is a set of packets that each decode on their own, some of which may be
//! missing. The transport collects them and lays them out as one unit, so the
//! decoder rides the same channel and the same thread as the others. Both ends
//! of that layout are here, so they cannot drift apart.

/// Bit 0 of a unit's flags byte: every critical packet arrived, by the
/// sender's own count. See `nesprotocol::pyrowave::CollectedFrame`.
const CRITICAL_COMPLETE: u8 = 1;

/// Lay a collected PyroWave frame out as one unit for the decode channel:
/// `[flags u8][count u32 LE]` then per packet `[len u32 LE][bytes]`.
pub fn encode<P: AsRef<[u8]>>(packets: &[P], critical_complete: bool) -> Vec<u8> {
    let bytes: usize = packets.iter().map(|p| p.as_ref().len() + 4).sum();
    let mut out = Vec::with_capacity(5 + bytes);
    out.push(if critical_complete {
        CRITICAL_COMPLETE
    } else {
        0
    });
    out.extend_from_slice(&(packets.len() as u32).to_le_bytes());
    for p in packets {
        let p = p.as_ref();
        out.extend_from_slice(&(p.len() as u32).to_le_bytes());
        out.extend_from_slice(p);
    }
    out
}

/// The packets of a unit, and whether its critical ones all arrived. `None`
/// for anything [`encode`] did not write.
pub fn decode(data: &[u8]) -> Option<(Vec<&[u8]>, bool)> {
    let (&flags, rest) = data.split_first()?;
    let count = u32::from_le_bytes(rest.get(..4)?.try_into().ok()?) as usize;
    let mut rest = &rest[4..];
    // Bounded by what the data can hold, so a corrupt count cannot size an
    // allocation.
    let mut packets = Vec::with_capacity(count.min(rest.len() / 4));
    for _ in 0..count {
        let len = u32::from_le_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let packet = rest.get(4..4 + len)?;
        packets.push(packet);
        rest = &rest[4 + len..];
    }
    rest.is_empty()
        .then_some((packets, flags & CRITICAL_COMPLETE != 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_unit_survives_the_channel() {
        let packets: Vec<Vec<u8>> = vec![vec![1; 8], vec![], vec![7; 1300]];
        for critical in [true, false] {
            let unit = encode(&packets, critical);
            let (back, c) = decode(&unit).expect("parses");
            assert_eq!(c, critical);
            assert_eq!(back, packets.iter().map(Vec::as_slice).collect::<Vec<_>>());
        }
    }

    /// A unit that is short or has bytes past its last packet did not come
    /// from `encode`, and reading it as one would invent packets.
    #[test]
    fn a_damaged_unit_is_refused() {
        let unit = encode(&[vec![1u8; 10], vec![2; 10]], true);
        for cut in 0..unit.len() {
            assert!(decode(&unit[..cut]).is_none(), "cut at {cut}");
        }
        let mut long = unit.clone();
        long.push(0);
        assert!(decode(&long).is_none());
        let mut huge = unit;
        huge[1..5].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode(&huge).is_none());
    }
}
