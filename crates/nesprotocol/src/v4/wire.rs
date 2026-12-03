//! v4 wire: the envelope every control message travels in, and the TLV list
//! every control body is.
//!
//! # Wire format
//!
//! ```text
//! [kind u16 LE] [flags u16 LE] [length u32 LE] [body]
//! ```
//!
//! and the body is a bare list of
//!
//! ```text
//! [tag u16 LE] [length u16 LE] [value]
//! ```
//!
//! with no count and no terminator: the body's length says where the list
//! ends. A body is at most [`MAX_CONTROL_BODY`]; a control message larger than
//! that is a bug in the sender, not a stream that needs a bigger buffer.
//!
//! # Why TLV
//!
//! v2 and v3 encoded control messages as fixed structs read by offset, so every
//! added field was a new layout and every reader had to know which layout it
//! was looking at. Here an unknown tag is skipped and returned to the caller
//! rather than being an error or a guess: a peer that predates a field ignores
//! it, and a peer that wants to forward it can.
//!
//! The one exception is a message that says it *requires* a feature this build
//! does not implement. Skipping that would mean acting on a message whose
//! meaning is unknown, which is how a "successful" handshake ends in a black
//! screen. [`decode_envelope`] refuses it instead, naming the bits.

use super::WireError;

/// `kind(2) + flags(2) + length(4)`.
pub const ENVELOPE_HEADER_LEN: usize = 8;

/// The largest control body this wire carries: 64 KiB.
///
/// A control message is a handshake, a catalog update or a descriptor. Anything
/// larger is media, which travels as datagrams, or a sender bug. Bounding it
/// means a header cannot make a receiver allocate megabytes before it has read
/// a single body byte.
pub const MAX_CONTROL_BODY: usize = 64 * 1024;

/// Envelope flags. A request and its response carry the same `kind`, so a
/// receiver can answer without a second message type per question.
pub const FLAG_REQUEST: u16 = 0x0001;
pub const FLAG_RESPONSE: u16 = 0x0002;

/// The feature mask a message requires of its reader.
///
/// A bitmask rather than a list, so "requires A and C" is one TLV and the
/// check is one `&`. Bits are assigned by whichever module implements the
/// feature; an unassigned bit is by definition unknown.
pub type FeatureSet = u64;

/// The features this build implements, and therefore will not refuse.
///
/// This is the single place a feature becomes known. Empty on purpose: the
/// wire and its framing are all that exist at this point, so *any* required
/// feature bit is one this build cannot honour, and refusing it is correct
/// rather than cautious. A module that implements a feature adds its bit here
/// when it lands.
pub const KNOWN_FEATURES: FeatureSet = 0;

/// Tag for the `required_features` TLV.
///
/// In the envelope's own range (`0x0001..=0x00FF`) because it constrains how
/// the whole message is read, not what one field means.
pub const TAG_REQUIRED_FEATURES: u16 = 0x0001;

/// One control message: a type, flags, and a TLV body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    /// Message type. Never 0 — see [`encode_envelope`].
    pub kind: u16,
    /// A combination of [`FLAG_REQUEST`] and [`FLAG_RESPONSE`].
    pub flags: u16,
    /// The TLV list, as [`put_tlv`] builds it.
    pub body: Vec<u8>,
}

/// One entry of a body, borrowed from it.
///
/// Borrowed, not copied: a descriptor's opaque codec config goes straight to
/// the decoder without a second allocation, and the body outlives every use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tlv<'a> {
    pub tag: u16,
    pub value: &'a [u8],
}

/// Append one TLV: `[tag u16 LE][length u16 LE][value]`.
///
/// # Panics
///
/// A value longer than a `u16` can describe. There is no way to encode it and
/// truncating it would produce a body that reads back as a different message,
/// so this is a caller bug rather than a wire condition. In practice the
/// [`MAX_CONTROL_BODY`] ceiling refuses such a message first.
pub fn put_tlv(out: &mut Vec<u8>, tag: u16, value: &[u8]) {
    assert!(
        value.len() <= u16::MAX as usize,
        "a TLV value of {} bytes does not fit a u16 length",
        value.len()
    );
    out.reserve(4 + value.len());
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(value);
}

/// Read a whole TLV body.
///
/// Every tag is returned, known or not: the caller decides what to do with a
/// tag it does not understand, and the one thing it must not do is let the
/// reader drop a field that a forwarding peer or a newer test wants to see.
///
/// # Errors
///
/// [`WireError::TlvHeaderTruncated`] when the list ends mid-header, and
/// [`WireError::TlvValueTruncated`] when a length reaches past the body. Both
/// are refusals rather than partial reads: a body cut short is not a shorter
/// message, it is a different one.
pub fn read_tlvs(body: &[u8]) -> Result<Vec<Tlv<'_>>, WireError> {
    let mut tlvs = Vec::new();
    let mut pos = 0;
    while pos < body.len() {
        let rest = &body[pos..];
        if rest.len() < 4 {
            return Err(WireError::TlvHeaderTruncated {
                offset: pos,
                remaining: rest.len(),
            });
        }
        let tag = u16::from_le_bytes([rest[0], rest[1]]);
        let len = u16::from_le_bytes([rest[2], rest[3]]) as usize;
        let value_start = pos + 4;
        let value_end = value_start + len;
        if value_end > body.len() {
            return Err(WireError::TlvValueTruncated {
                offset: pos,
                tag,
                len,
                remaining: body.len() - value_start,
            });
        }
        tlvs.push(Tlv {
            tag,
            value: &body[value_start..value_end],
        });
        pos = value_end;
    }
    Ok(tlvs)
}

/// The value of the last TLV with `tag`, if the body carries one.
///
/// Last, not first: a body that repeats a tag is read the way every
/// last-write-wins protocol reads one, and a sender that appends an updated
/// field is understood without a new mechanism.
pub fn find_tlv<'a>(tlvs: &[Tlv<'a>], tag: u16) -> Option<&'a [u8]> {
    tlvs.iter()
        .rev()
        .find(|tlv| tlv.tag == tag)
        .map(|tlv| tlv.value)
}

/// The bits of `required` this build does not implement.
pub fn missing_features(required: FeatureSet) -> FeatureSet {
    required & !KNOWN_FEATURES
}

/// Refuse a body that requires a feature this build lacks.
///
/// Public because media extensions are TLV lists too, and a later module that
/// reads one directly must apply the same rule rather than invent a second.
pub fn check_required_features(body: &[u8]) -> Result<(), WireError> {
    for tlv in read_tlvs(body)? {
        if tlv.tag != TAG_REQUIRED_FEATURES {
            continue;
        }
        if tlv.value.len() != 8 {
            return Err(WireError::BadRequiredFeatures {
                len: tlv.value.len(),
            });
        }
        // Exactly eight bytes: a mask is not a prefix of one, and guessing what
        // a short one meant is the same mistake as skipping an unknown bit.
        let mask: [u8; 8] = tlv.value.try_into().expect("checked to be 8 bytes");
        let unknown = missing_features(FeatureSet::from_le_bytes(mask));
        if unknown != 0 {
            return Err(WireError::UnsupportedRequiredFeature { unknown });
        }
    }
    Ok(())
}

/// Append one envelope: `[kind u16 LE][flags u16 LE][length u32 LE][body]`.
///
/// # Errors
///
/// [`WireError::ZeroKind`] for message type 0, and [`WireError::BodyTooLarge`]
/// past [`MAX_CONTROL_BODY`]. Nothing is appended in either case, so a caller
/// that builds a batch in one buffer does not have to truncate it back.
pub fn encode_envelope(out: &mut Vec<u8>, message: &Envelope) -> Result<(), WireError> {
    if message.kind == 0 {
        return Err(WireError::ZeroKind);
    }
    if message.body.len() > MAX_CONTROL_BODY {
        return Err(WireError::BodyTooLarge {
            len: message.body.len(),
            max: MAX_CONTROL_BODY,
        });
    }
    out.reserve(ENVELOPE_HEADER_LEN + message.body.len());
    out.extend_from_slice(&message.kind.to_le_bytes());
    out.extend_from_slice(&message.flags.to_le_bytes());
    // The body already fits `MAX_CONTROL_BODY`, so the cast cannot lose bits.
    out.extend_from_slice(&(message.body.len() as u32).to_le_bytes());
    out.extend_from_slice(&message.body);
    Ok(())
}

/// Read exactly one envelope from the front of `buf`.
///
/// # Errors
///
/// * [`WireError::TruncatedEnvelope`] — shorter than the header.
/// * [`WireError::ZeroKind`] — message type 0.
/// * [`WireError::BodyTooLarge`] — the declared body is over the limit, checked
///   before waiting for bytes that may never come.
/// * [`WireError::TruncatedBody`] — the length named more than arrived.
/// * [`WireError::TrailingBytes`] — more than one message in `buf`.
/// * Whatever [`read_tlvs`] reports — a control body is a TLV list, and a body
///   that is not one is refused here rather than at the first field read.
/// * [`WireError::UnsupportedRequiredFeature`] — the body requires a feature
///   this build lacks. Refused at the envelope, before any handler sees it, so
///   no handler can act on a message it only half understands.
pub fn decode_envelope(buf: &[u8]) -> Result<Envelope, WireError> {
    if buf.len() < ENVELOPE_HEADER_LEN {
        return Err(WireError::TruncatedEnvelope {
            need: ENVELOPE_HEADER_LEN,
            got: buf.len(),
        });
    }
    let kind = u16::from_le_bytes([buf[0], buf[1]]);
    let flags = u16::from_le_bytes([buf[2], buf[3]]);
    let len = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;

    if kind == 0 {
        return Err(WireError::ZeroKind);
    }
    if len > MAX_CONTROL_BODY {
        return Err(WireError::BodyTooLarge {
            len,
            max: MAX_CONTROL_BODY,
        });
    }
    let end = ENVELOPE_HEADER_LEN + len;
    if buf.len() < end {
        return Err(WireError::TruncatedBody {
            len,
            got: buf.len() - ENVELOPE_HEADER_LEN,
        });
    }
    if buf.len() > end {
        return Err(WireError::TrailingBytes {
            extra: buf.len() - end,
        });
    }

    let body = buf[ENVELOPE_HEADER_LEN..end].to_vec();
    check_required_features(&body)?;
    Ok(Envelope { kind, flags, body })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tag no version of this wire defines. Anything the reader does not
    /// recognise must survive a round trip untouched.
    const UNKNOWN_TAG: u16 = 0xEE01;
    /// A message type no version of this wire defines either.
    const UNKNOWN_KIND: u16 = 0x0101;

    fn body_of(entries: &[(u16, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (tag, value) in entries {
            put_tlv(&mut body, *tag, value);
        }
        body
    }

    fn encoded(message: &Envelope) -> Vec<u8> {
        let mut bytes = Vec::new();
        encode_envelope(&mut bytes, message).expect("encodes");
        bytes
    }

    #[test]
    fn an_envelope_round_trips_with_unknown_tlvs_preserved() {
        let body = body_of(&[
            (TAG_REQUIRED_FEATURES, &0u64.to_le_bytes()),
            (UNKNOWN_TAG, b"a field from a later version"),
            (0x0002, &[0xAA; 3]),
        ]);
        let sent = Envelope {
            kind: UNKNOWN_KIND,
            flags: FLAG_REQUEST,
            body,
        };

        let got = decode_envelope(&encoded(&sent)).expect("decodes");
        assert_eq!(got, sent, "every byte of the envelope survives");

        let tlvs = read_tlvs(&got.body).expect("reads");
        assert_eq!(tlvs.len(), 3, "a tag is not dropped for being unknown");
        assert_eq!(tlvs[1].tag, UNKNOWN_TAG);
        assert_eq!(tlvs[1].value, b"a field from a later version");
        assert_eq!(
            find_tlv(&tlvs, UNKNOWN_TAG),
            Some(&b"a field from a later version"[..])
        );
        assert_eq!(find_tlv(&tlvs, 0x7777), None, "an absent tag is absent");
    }

    /// An empty body is a legal message — a bare request with nothing to say —
    /// and must not be confused with a truncated one.
    #[test]
    fn an_envelope_with_no_body_round_trips() {
        let sent = Envelope {
            kind: 7,
            flags: FLAG_REQUEST | FLAG_RESPONSE,
            body: Vec::new(),
        };
        let got = decode_envelope(&encoded(&sent)).expect("decodes");
        assert_eq!(got, sent);
        assert!(read_tlvs(&got.body).expect("reads").is_empty());
    }

    #[test]
    fn a_truncated_envelope_is_refused() {
        let sent = Envelope {
            kind: 7,
            flags: 0,
            body: vec![1, 2, 3, 4],
        };
        let bytes = encoded(&sent);
        assert_eq!(bytes.len(), ENVELOPE_HEADER_LEN + 4);

        // Cut anywhere inside it and it is not a message.
        for cut in 0..bytes.len() {
            let got = decode_envelope(&bytes[..cut]);
            assert!(got.is_err(), "{cut} bytes was read as a message");
        }
        assert_eq!(
            decode_envelope(&bytes[..3]),
            Err(WireError::TruncatedEnvelope { need: 8, got: 3 }),
            "a short header says so, rather than reading past itself"
        );
        assert_eq!(
            decode_envelope(&bytes[..10]),
            Err(WireError::TruncatedBody { len: 4, got: 2 }),
            "a length field is a claim about bytes that must have arrived"
        );
    }

    #[test]
    fn a_tlv_that_runs_past_the_body_is_refused() {
        // tag 0x0201, length 10, two bytes of value.
        let body = [0x01, 0x02, 0x0A, 0x00, 0xAA, 0xBB];
        assert_eq!(
            read_tlvs(&body),
            Err(WireError::TlvValueTruncated {
                offset: 0,
                tag: 0x0201,
                len: 10,
                remaining: 2,
            })
        );

        // A body that ends inside a TLV header is not a short TLV; there is no
        // tag to name.
        assert_eq!(
            read_tlvs(&body[..3]),
            Err(WireError::TlvHeaderTruncated {
                offset: 0,
                remaining: 3,
            })
        );

        // A second, well-formed TLV does not excuse the first overrunning.
        let mut split = body.to_vec();
        split.extend_from_slice(&[0x03, 0x00, 0x00, 0x00]);
        assert!(matches!(
            read_tlvs(&split),
            Err(WireError::TlvValueTruncated { .. })
        ));

        // And the envelope refuses it too: a control body is a TLV list.
        let mut bytes = Vec::new();
        encode_envelope(
            &mut bytes,
            &Envelope {
                kind: 9,
                flags: 0,
                body: body.to_vec(),
            },
        )
        .expect("the envelope itself is well formed");
        assert!(matches!(
            decode_envelope(&bytes),
            Err(WireError::TlvValueTruncated { .. })
        ));
    }

    #[test]
    fn an_unknown_required_feature_is_reported_not_ignored() {
        // A bit no build here implements. Reading the message as though the
        // feature were absent is the failure this refuses.
        let unknown: FeatureSet = 1 << 40;
        let body = body_of(&[(TAG_REQUIRED_FEATURES, &unknown.to_le_bytes())]);
        let bytes = encoded(&Envelope {
            kind: 0x0201,
            flags: 0,
            body,
        });

        assert_eq!(
            decode_envelope(&bytes),
            Err(WireError::UnsupportedRequiredFeature { unknown })
        );
    }

    /// Whatever this build does implement must not fail its own messages, and a
    /// message that requires one known and one unknown feature names only the
    /// unknown bit.
    #[test]
    fn a_required_feature_this_build_knows_is_accepted() {
        let body = body_of(&[(TAG_REQUIRED_FEATURES, &KNOWN_FEATURES.to_le_bytes())]);
        let bytes = encoded(&Envelope {
            kind: 0x0201,
            flags: 0,
            body,
        });
        assert!(
            decode_envelope(&bytes).is_ok(),
            "a build refuses only features it lacks"
        );

        let unknown: FeatureSet = 1 << 40;
        let mixed = KNOWN_FEATURES | unknown;
        let body = body_of(&[(TAG_REQUIRED_FEATURES, &mixed.to_le_bytes())]);
        let bytes = encoded(&Envelope {
            kind: 0x0201,
            flags: 0,
            body,
        });
        assert_eq!(
            decode_envelope(&bytes),
            Err(WireError::UnsupportedRequiredFeature { unknown })
        );
    }

    /// A required-features value is a bitmask, not a prefix of one: a truncated
    /// mask would read as requiring fewer features than the sender meant.
    #[test]
    fn a_required_features_value_that_is_not_a_bitmask_is_refused() {
        for bad in [&[][..], &[0x01][..], &[0x01; 9][..]] {
            let body = body_of(&[(TAG_REQUIRED_FEATURES, bad)]);
            let bytes = encoded(&Envelope {
                kind: 0x0201,
                flags: 0,
                body,
            });
            assert_eq!(
                decode_envelope(&bytes),
                Err(WireError::BadRequiredFeatures { len: bad.len() }),
                "{} bytes",
                bad.len()
            );
        }
    }

    #[test]
    fn a_body_over_64_kib_is_refused() {
        let too_big = vec![0u8; MAX_CONTROL_BODY + 1];
        let mut bytes = Vec::new();
        assert_eq!(
            encode_envelope(
                &mut bytes,
                &Envelope {
                    kind: 1,
                    flags: 0,
                    body: too_big.clone(),
                }
            ),
            Err(WireError::BodyTooLarge {
                len: MAX_CONTROL_BODY + 1,
                max: MAX_CONTROL_BODY,
            })
        );
        assert!(bytes.is_empty(), "a refused message writes nothing");

        // And the same claim is refused on the way in, before any body is
        // waited for: a length field is the sender's word, not a buffer size.
        let mut hostile = Vec::new();
        hostile.extend_from_slice(&1u16.to_le_bytes());
        hostile.extend_from_slice(&0u16.to_le_bytes());
        hostile.extend_from_slice(&((MAX_CONTROL_BODY + 1) as u32).to_le_bytes());
        assert_eq!(
            decode_envelope(&hostile),
            Err(WireError::BodyTooLarge {
                len: MAX_CONTROL_BODY + 1,
                max: MAX_CONTROL_BODY,
            })
        );

        // Exactly the limit is legal.
        let at_limit = Envelope {
            kind: 1,
            flags: 0,
            body: vec![0u8; MAX_CONTROL_BODY],
        };
        assert_eq!(
            decode_envelope(&encoded(&at_limit))
                .expect("decodes")
                .body
                .len(),
            MAX_CONTROL_BODY
        );
    }

    /// The envelope's length field frames exactly one message. Bytes after it
    /// belong to the next one, and a caller that has not split them has a bug
    /// this reports rather than hides.
    #[test]
    fn bytes_after_the_envelope_are_refused() {
        let mut bytes = encoded(&Envelope {
            kind: 3,
            flags: 0,
            body: vec![0; 2],
        });
        bytes.extend_from_slice(&[0xFF; 5]);
        assert_eq!(
            decode_envelope(&bytes),
            Err(WireError::TrailingBytes { extra: 5 })
        );
    }

    /// The spec says a message type is nonzero, so zero cannot be silently
    /// accepted as "no message" — a reader would have no arm for it.
    #[test]
    fn a_zero_message_type_is_refused() {
        let message = Envelope {
            kind: 0,
            flags: FLAG_REQUEST,
            body: Vec::new(),
        };
        let mut bytes = vec![0, 0, 1, 0, 0, 0, 0, 0];
        assert_eq!(
            encode_envelope(&mut bytes, &message),
            Err(WireError::ZeroKind)
        );
        assert_eq!(bytes, vec![0, 0, 1, 0, 0, 0, 0, 0], "nothing appended");
        assert_eq!(
            decode_envelope(&[0, 0, 1, 0, 0, 0, 0, 0]),
            Err(WireError::ZeroKind)
        );
    }

    /// The body length is little-endian and 32 bits wide; a big-endian reader
    /// would see a 64 MiB message in a 4-byte one.
    #[test]
    fn the_envelope_layout_is_the_documented_one() {
        let bytes = encoded(&Envelope {
            kind: 0x0201,
            flags: 0x0003,
            body: vec![0xAA, 0xBB],
        });
        assert_eq!(
            bytes,
            vec![0x01, 0x02, 0x03, 0x00, 0x02, 0x00, 0x00, 0x00, 0xAA, 0xBB]
        );

        let mut tlv = Vec::new();
        put_tlv(&mut tlv, 0x0403, &[0xCC]);
        assert_eq!(tlv, vec![0x03, 0x04, 0x01, 0x00, 0xCC]);
    }

    /// A tag longer than a `u16` length cannot be encoded, and truncating it
    /// would produce a body that reads back as a different message.
    #[test]
    #[should_panic(expected = "does not fit a u16 length")]
    fn a_tlv_value_past_a_u16_is_a_programming_error() {
        put_tlv(&mut Vec::new(), 1, &vec![0u8; u16::MAX as usize + 1]);
    }
}
