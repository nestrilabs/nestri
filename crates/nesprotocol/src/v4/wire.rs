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

/// Width of the control stream's frame prefix: `u32` little-endian.
///
/// The control stream is a byte stream, not a datagram stream: it needs a
/// boundary before the envelope's own header can be trusted. This is that
/// boundary, and it is deliberately the same number on both sides of the
/// connection.
pub const CONTROL_FRAME_PREFIX_LEN: usize = 4;

/// The largest control frame this wire carries: one envelope at the body
/// ceiling, header included.
pub const MAX_CONTROL_FRAME_LEN: usize = MAX_CONTROL_BODY + ENVELOPE_HEADER_LEN;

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

// ── Tag ranges and envelope kinds ───────────────────────────────
//
// The 16-bit control space is partitioned so a module can add a field or a
// message kind without picking a number another module already owns. The
// ranges are the whole contract; a number means nothing outside the range it
// was assigned in.
//
//   0x0000           never used: a zero tag reads as "no field" in code
//                    that checks for it, so nothing may mean anything by it.
//   0x0001..=0x00FF  envelope-level tags. Constrain how the whole message is
//                    read, whatever its kind. `TAG_REQUIRED_FEATURES` is
//                    0x0001.
//   0x0100..=0x01FF  control message envelope kinds: one per control message
//                    type. These are kind values, not tags, so they reserve
//                    no tag numbers.
//   0x0200..=0x021F  audio descriptor fields, read inside the audio
//                    descriptor's own length-delimited TLV value.
//   0x0220..=0x023F  video descriptor fields, read inside the video
//                    descriptor's own length-delimited TLV value.
//   0x0240..=0x025F  receiver report and clock probe fields.
//   0x0260..=0x0261  stream descriptor wrapper tags: the descriptor kind and
//                    the nested audio body, read only inside a stream
//                    descriptor's own length-delimited TLV value.
//   0x0262..=0x7FFF  other control field tags: the fields of a control
//                    message that no narrower block above owns.
//   0x8000..=0xFFFF  media-extension tags, per-packet fields in the datagram
//                    extension area.
//
// A new field goes in the range of the thing it belongs to. Nothing is
// reassigned across ranges, so a reader can tell from the number alone which
// of its handlers should have understood it.

/// Tag for the `required_features` TLV.
///
/// In the envelope-level range (`0x0001..=0x00FF`): it constrains how the whole
/// message is read, not what one field means, so it is checked before any
/// per-message handler sees the body.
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
/// A value is at most 65535 bytes — that is what the 16-bit length can say. A
/// field larger than that (an opaque codec config, say) must be split across
/// several TLVs of its own, since the wire has no length escape and the
/// envelope's [`MAX_CONTROL_BODY`] ceiling is only 64 KiB anyway.
///
/// # Panics
///
/// A value longer than 65535 bytes. There is no way to encode it and
/// truncating it would produce a body that reads back as a different message,
/// so this is a caller bug rather than a wire condition. In practice the
/// [`MAX_CONTROL_BODY`] ceiling refuses such a message first.
pub fn put_tlv(out: &mut Vec<u8>, tag: u16, value: &[u8]) {
    assert!(
        value.len() <= u16::MAX as usize,
        "a TLV value of {} bytes exceeds the 65535-byte limit; split the field across TLVs",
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
/// A caller that only needs to know whether the body is a list — a per-packet
/// framing check — wants [`validate_tlvs`], which walks the same entries without
/// collecting them.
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
        let (tlv, next) = next_tlv(body, pos)?;
        tlvs.push(tlv);
        pos = next;
    }
    Ok(tlvs)
}

/// Check that `body` is a well-formed TLV list without collecting it.
///
/// The same walk as [`read_tlvs`] without the `Vec`. For a body whose entries
/// are validated and then re-read by a specific reader — a media datagram's
/// extension area is the case it exists for — this is the framing check without
/// a per-packet allocation. A body that is not a list is refused exactly as
/// [`read_tlvs`] refuses it, with the same offsets and lengths.
pub fn validate_tlvs(body: &[u8]) -> Result<(), WireError> {
    let mut pos = 0;
    while pos < body.len() {
        pos = next_tlv(body, pos)?.1;
    }
    Ok(())
}

/// The TLV at `pos`, and the offset just past it.
///
/// One walker for both readers above, so "is this a list" and "what is in it"
/// can never disagree about where an entry starts or where a length may reach.
fn next_tlv(body: &[u8], pos: usize) -> Result<(Tlv<'_>, usize), WireError> {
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
    Ok((
        Tlv {
            tag,
            value: &body[value_start..value_end],
        },
        value_end,
    ))
}

/// The value of the last TLV with `tag`, if the body carries one.
///
/// Last, not first, and only for **scalar** fields: a body that repeats a tag
/// is read the way every last-write-wins protocol reads one, so a sender that
/// appends an updated field is understood without a new mechanism.
///
/// `required_features` is the exception and must not be read through here. Its
/// masks are **cumulative**: every occurrence contributes its bits and a later
/// mask cannot relax an earlier requirement, or a sender could smuggle a
/// required feature past a reader by repeating the tag with a weaker mask.
/// Use [`check_required_features`] (or [`check_required_features_against`]),
/// which walks every occurrence instead of picking one.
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

/// Refuse a body that requires features `known` lacks, naming `kind` in the
/// error.
///
/// `known` is explicit rather than always [`KNOWN_FEATURES`] so a caller that
/// has negotiated a feature set can apply the same rule to it — and so the
/// check can be tested without first implementing a feature.
///
/// Every `required_features` occurrence contributes. The masks are cumulative,
/// not last-write-wins: a body that asks for bit 3 and then repeats the tag
/// with zero still requires bit 3. Picking one mask would let a sender relax a
/// requirement by repeating it.
pub fn check_required_features_against(
    known: FeatureSet,
    kind: u16,
    body: &[u8],
) -> Result<(), WireError> {
    for tlv in read_tlvs(body)? {
        if tlv.tag != TAG_REQUIRED_FEATURES {
            continue;
        }
        if tlv.value.len() != 8 {
            return Err(WireError::BadRequiredFeatures {
                kind,
                len: tlv.value.len(),
            });
        }
        // Exactly eight bytes: a mask is not a prefix of one, and guessing what
        // a short one meant is the same mistake as skipping an unknown bit.
        let mask: [u8; 8] = tlv.value.try_into().expect("checked to be 8 bytes");
        let unknown = FeatureSet::from_le_bytes(mask) & !known;
        if unknown != 0 {
            return Err(WireError::UnsupportedRequiredFeature { kind, unknown });
        }
    }
    Ok(())
}

/// Refuse a body that requires a feature this build lacks, naming the message.
pub fn check_required_features_for(kind: u16, body: &[u8]) -> Result<(), WireError> {
    check_required_features_against(KNOWN_FEATURES, kind, body)
}

/// Refuse a body that requires a feature this build lacks.
///
/// Public because media extensions are TLV lists too, and a later module that
/// reads one directly must apply the same rule rather than invent a second.
/// The kind is unknown here; [`check_required_features_for`] names it in the
/// error when the caller has one.
pub fn check_required_features(body: &[u8]) -> Result<(), WireError> {
    check_required_features_for(0, body)
}

/// Append one envelope: `[kind u16 LE][flags u16 LE][length u32 LE][body]`.
///
/// Writes exactly one message. [`decode_envelope`] reads exactly one message
/// back, so a caller that puts several in one buffer is the one that has to
/// split them: either on the 8-byte header or with [`decode_envelope_prefix`].
///
/// # Errors
///
/// [`WireError::ZeroKind`] for message type 0, [`WireError::BodyTooLarge`] past
/// [`MAX_CONTROL_BODY`], and whatever [`read_tlvs`] reports for a body that is
/// not a TLV list. A sender must not be able to emit a message its own decoder
/// refuses. Nothing is appended in any case, so a caller does not have to
/// truncate its buffer back.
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
    // A body that does not read back as a TLV list is not a message this wire
    // defines, and emitting it would push the failure onto the far end. The
    // walk validates framing without collecting entries the sender will never
    // read.
    validate_tlvs(&message.body)?;
    out.reserve(ENVELOPE_HEADER_LEN + message.body.len());
    out.extend_from_slice(&message.kind.to_le_bytes());
    out.extend_from_slice(&message.flags.to_le_bytes());
    // The body already fits `MAX_CONTROL_BODY`, so the cast cannot lose bits.
    out.extend_from_slice(&(message.body.len() as u32).to_le_bytes());
    out.extend_from_slice(&message.body);
    Ok(())
}

/// Append one control-stream frame: `[length u32 LE][envelope]`.
///
/// The length is the envelope's own length, not the body's. This is the
/// boundary a stream reader uses before it trusts any byte of the envelope, so
/// both sides must frame identically: the host and the client call these two
/// functions rather than spelling the prefix twice.
///
/// # Errors
///
/// [`WireError::EmptyControlFrame`] for no bytes at all, and
/// [`WireError::ControlFrameTooLarge`] when the envelope is past
/// [`MAX_CONTROL_FRAME_LEN`]. Nothing is appended in either case.
pub fn encode_control_frame(out: &mut Vec<u8>, envelope: &[u8]) -> Result<(), WireError> {
    if envelope.is_empty() {
        return Err(WireError::EmptyControlFrame {
            len: 0,
            need: ENVELOPE_HEADER_LEN,
        });
    }
    if envelope.len() > MAX_CONTROL_FRAME_LEN {
        return Err(WireError::ControlFrameTooLarge {
            len: envelope.len(),
            max: MAX_CONTROL_FRAME_LEN,
        });
    }
    // `MAX_CONTROL_FRAME_LEN` is far below `u32::MAX`, so this cast is exact.
    out.reserve(CONTROL_FRAME_PREFIX_LEN + envelope.len());
    out.extend_from_slice(&(envelope.len() as u32).to_le_bytes());
    out.extend_from_slice(envelope);
    Ok(())
}

/// The frame length named by a prefix, validated before any allocation.
///
/// A stream reader has only the four prefix bytes at this point. It must be
/// able to refuse a zero or oversized frame without believing the number.
///
/// # Errors
///
/// [`WireError::TruncatedControlFramePrefix`] for fewer than
/// [`CONTROL_FRAME_PREFIX_LEN`] bytes, [`WireError::EmptyControlFrame`] for
/// zero, and [`WireError::ControlFrameTooLarge`] past
/// [`MAX_CONTROL_FRAME_LEN`].
pub fn control_frame_len(prefix: &[u8]) -> Result<usize, WireError> {
    if prefix.len() < CONTROL_FRAME_PREFIX_LEN {
        return Err(WireError::TruncatedControlFramePrefix {
            need: CONTROL_FRAME_PREFIX_LEN,
            got: prefix.len(),
        });
    }
    let len = u32::from_le_bytes([prefix[0], prefix[1], prefix[2], prefix[3]]) as usize;
    if len == 0 {
        return Err(WireError::EmptyControlFrame {
            len,
            need: ENVELOPE_HEADER_LEN,
        });
    }
    if len > MAX_CONTROL_FRAME_LEN {
        return Err(WireError::ControlFrameTooLarge {
            len,
            max: MAX_CONTROL_FRAME_LEN,
        });
    }
    Ok(len)
}

/// Read one control-stream frame from the front of `buf`.
///
/// Returns the envelope bytes and how many bytes the frame occupied, so a
/// reader holding several frames can drain them without copying. Bytes after
/// the first frame are left to the caller.
///
/// # Errors
///
/// [`WireError::TruncatedControlFramePrefix`], [`WireError::EmptyControlFrame`],
/// [`WireError::ControlFrameTooLarge`] from [`control_frame_len`], and
/// [`WireError::TruncatedControlFrame`] when the buffer ends before the named
/// length arrives.
pub fn decode_control_frame(buf: &[u8]) -> Result<(&[u8], usize), WireError> {
    let len = control_frame_len(buf)?;
    let end = CONTROL_FRAME_PREFIX_LEN + len;
    if buf.len() < end {
        return Err(WireError::TruncatedControlFrame {
            len,
            got: buf.len() - CONTROL_FRAME_PREFIX_LEN,
        });
    }
    Ok((&buf[CONTROL_FRAME_PREFIX_LEN..end], end))
}

/// Read exactly one envelope from the front of `buf`.
///
/// Strict about it: anything after the first message is refused rather than
/// silently dropped. A stream reader that holds several messages should call
/// [`decode_envelope_prefix`] and keep the tail.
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
///   no handler can act on a message it only half understands. The error names
///   the envelope's kind.
pub fn decode_envelope(buf: &[u8]) -> Result<Envelope, WireError> {
    let (message, consumed) = decode_envelope_prefix(buf)?;
    if buf.len() > consumed {
        return Err(WireError::TrailingBytes {
            extra: buf.len() - consumed,
        });
    }
    Ok(message)
}

/// Read one envelope from the front of `buf`, returning it and how many bytes
/// it occupied.
///
/// The stream-reader form. Everything after the returned length belongs to the
/// next message and is left to the caller, so a buffer holding several frames
/// can be drained in a loop without copying:
///
/// ```text
/// let (message, n) = decode_envelope_prefix(&buf)?;
/// buf.drain(..n);
/// ```
///
/// The checks are [`decode_envelope`]'s, minus the strictness about what
/// follows: a truncated *tail* is still a refusal, but a complete message
/// followed by more bytes is not an error here.
pub fn decode_envelope_prefix(buf: &[u8]) -> Result<(Envelope, usize), WireError> {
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

    let body = buf[ENVELOPE_HEADER_LEN..end].to_vec();
    check_required_features_for(kind, &body)?;
    Ok((Envelope { kind, flags, body }, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tag no version of this wire defines. Anything the reader does not
    /// recognise must survive a round trip untouched.
    const UNKNOWN_TAG: u16 = 0xEE01;
    /// A message type no version of this wire defines either. Chosen outside
    /// every assigned block so it stays unknown as modules claim kinds.
    const UNKNOWN_KIND: u16 = 0x7E01;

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
        // A legal body — one empty TLV — so every refusal below is about the
        // bytes being cut short, not about the body being malformed.
        let sent = Envelope {
            kind: 7,
            flags: 0,
            body: body_of(&[(0x0200, &[])]),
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
        assert_eq!(
            decode_envelope_prefix(&bytes[..10]),
            Err(WireError::TruncatedBody { len: 4, got: 2 }),
            "the prefix reader refuses a short tail too"
        );
    }

    #[test]
    fn validate_tlvs_agrees_with_read_tlvs_without_collecting() {
        let body = body_of(&[(0x0200, &[]), (0x0201, &[0xAA, 0xBB])]);
        assert_eq!(validate_tlvs(&body), Ok(()));
        assert_eq!(validate_tlvs(&body), read_tlvs(&body).map(|_| ()));

        // The two refusals, and an empty body, behave identically: the walk is
        // one walk, so "is this a list" cannot disagree with "what is in it".
        for bad in [
            &[0x01, 0x02, 0x0A, 0x00, 0xAA, 0xBB][..], // length past the body
            &[0x01, 0x02, 0x00][..],                   // ends mid-header
        ] {
            assert_eq!(validate_tlvs(bad), read_tlvs(bad).map(|_| ()), "{bad:02x?}");
            assert!(validate_tlvs(bad).is_err());
        }
        assert_eq!(validate_tlvs(&[]), Ok(()));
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

        // And the envelope refuses it too: a control body is a TLV list. The
        // bytes are assembled by hand because a sender may no longer emit an
        // invalid body — that is the point of the encode-side check.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&9u16.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&body);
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
            Err(WireError::UnsupportedRequiredFeature {
                kind: 0x0201,
                unknown,
            })
        );
    }

    /// The refusal has to say which message it was about: a session that asked
    /// two questions learns nothing from "something was unsupported".
    #[test]
    fn a_required_feature_refusal_names_the_message_kind() {
        let unknown: FeatureSet = 1 << 40;
        let bytes = encoded(&Envelope {
            kind: 0x0207,
            flags: FLAG_REQUEST,
            body: body_of(&[(TAG_REQUIRED_FEATURES, &unknown.to_le_bytes())]),
        });
        assert_eq!(
            decode_envelope(&bytes),
            Err(WireError::UnsupportedRequiredFeature {
                kind: 0x0207,
                unknown,
            })
        );

        let bytes = encoded(&Envelope {
            kind: 0x0208,
            flags: FLAG_REQUEST,
            body: body_of(&[(TAG_REQUIRED_FEATURES, &[0x01])]),
        });
        assert_eq!(
            decode_envelope(&bytes),
            Err(WireError::BadRequiredFeatures {
                kind: 0x0208,
                len: 1,
            })
        );
    }

    /// The check against an explicit mask, which is how a peer that has
    /// negotiated a feature set applies it. A message requiring a subset of
    /// what the peer has is accepted; the missing bits are named otherwise.
    #[test]
    fn a_required_feature_the_peer_knows_is_accepted() {
        let requires_one = body_of(&[(TAG_REQUIRED_FEATURES, &0b001u64.to_le_bytes())]);
        assert!(
            check_required_features_against(0b101, 0x0201, &requires_one).is_ok(),
            "a subset of what the peer has is a requirement it can meet"
        );
        assert!(
            check_required_features_against(0b001, 0x0201, &requires_one).is_ok(),
            "exactly what it has is fine too"
        );

        let requires_extra = body_of(&[(TAG_REQUIRED_FEATURES, &0b1101u64.to_le_bytes())]);
        assert_eq!(
            check_required_features_against(0b101, 0x0201, &requires_extra),
            Err(WireError::UnsupportedRequiredFeature {
                kind: 0x0201,
                unknown: 0b1000,
            }),
            "only the missing bit is named, not the whole mask"
        );

        // And the build's own wrapper agrees with the constant it wraps.
        let bytes = encoded(&Envelope {
            kind: 0x0201,
            flags: 0,
            body: body_of(&[(TAG_REQUIRED_FEATURES, &KNOWN_FEATURES.to_le_bytes())]),
        });
        assert!(decode_envelope(&bytes).is_ok());
    }

    /// Required-feature masks are cumulative. Every occurrence contributes, so
    /// a duplicate cannot relax an earlier requirement — which is exactly what
    /// reading one mask (the last, say) would allow.
    #[test]
    fn duplicate_required_feature_masks_are_cumulative() {
        // (a) every occurrence of a mask the peer knows is accepted.
        let duplicates = body_of(&[
            (TAG_REQUIRED_FEATURES, &0b001u64.to_le_bytes()),
            (TAG_REQUIRED_FEATURES, &0b100u64.to_le_bytes()),
        ]);
        assert!(check_required_features_against(0b101, 0x0201, &duplicates).is_ok());
        assert_eq!(read_tlvs(&duplicates).expect("reads").len(), 2, "both kept");

        // (b) an unknown bit in an earlier mask is still refused when a later
        // duplicate says zero: the last mask does not win.
        let relaxed = body_of(&[
            (TAG_REQUIRED_FEATURES, &0b1000u64.to_le_bytes()),
            (TAG_REQUIRED_FEATURES, &0u64.to_le_bytes()),
        ]);
        assert_eq!(
            check_required_features_against(0, 0x0201, &relaxed),
            Err(WireError::UnsupportedRequiredFeature {
                kind: 0x0201,
                unknown: 0b1000,
            })
        );
        let bytes = encoded(&Envelope {
            kind: 0x0201,
            flags: 0,
            body: relaxed,
        });
        assert_eq!(
            decode_envelope(&bytes),
            Err(WireError::UnsupportedRequiredFeature {
                kind: 0x0201,
                unknown: 0b1000,
            }),
            "a duplicate zero does not cancel an earlier requirement"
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
                Err(WireError::BadRequiredFeatures {
                    kind: 0x0201,
                    len: bad.len(),
                }),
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
            body: body_of(&[(0x0200, &[])]),
        });
        bytes.extend_from_slice(&[0xFF; 5]);
        assert_eq!(
            decode_envelope(&bytes),
            Err(WireError::TrailingBytes { extra: 5 })
        );
    }

    /// The stream reader's form: one message in, its length out, the rest left
    /// for the next call.
    #[test]
    fn a_buffer_with_two_messages_is_drained_by_the_prefix_reader() {
        let first = Envelope {
            kind: 0x0201,
            flags: FLAG_REQUEST,
            body: body_of(&[(0x0200, &[0x11])]),
        };
        let second = Envelope {
            kind: 0x0202,
            flags: FLAG_RESPONSE,
            body: body_of(&[(0x0200, &[0x22])]),
        };
        let first_bytes = encoded(&first);
        let second_bytes = encoded(&second);
        let first_len = first_bytes.len();
        let second_len = second_bytes.len();
        let mut bytes = first_bytes;
        bytes.extend_from_slice(&second_bytes);

        // Strict decoding still refuses a buffer with two messages in it.
        assert_eq!(
            decode_envelope(&bytes),
            Err(WireError::TrailingBytes { extra: second_len })
        );

        let (got, consumed) = decode_envelope_prefix(&bytes).expect("first message");
        assert_eq!(got, first);
        assert_eq!(consumed, first_len);

        let (got, consumed_tail) =
            decode_envelope_prefix(&bytes[consumed..]).expect("second message");
        assert_eq!(got, second);
        assert_eq!(consumed_tail, second_len);
        assert_eq!(consumed + consumed_tail, bytes.len(), "the whole buffer");

        // A tail that stops mid-message is a refusal, not a short read.
        assert_eq!(
            decode_envelope_prefix(&bytes[first_len..first_len + 3]),
            Err(WireError::TruncatedEnvelope { need: 8, got: 3 })
        );
        assert_eq!(
            decode_envelope_prefix(&bytes[first_len..first_len + 10]),
            Err(WireError::TruncatedBody { len: 5, got: 2 })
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
        // An empty TLV: tag 0x0200, length 0 — four bytes, the shortest body.
        let bytes = encoded(&Envelope {
            kind: 0x0201,
            flags: 0x0003,
            body: body_of(&[(0x0200, &[])]),
        });
        assert_eq!(
            &bytes[..8],
            &[0x01, 0x02, 0x03, 0x00, 0x04, 0x00, 0x00, 0x00]
        );
        assert_eq!(&bytes[8..], &[0x00, 0x02, 0x00, 0x00]);

        let mut tlv = Vec::new();
        put_tlv(&mut tlv, 0x0403, &[0xCC]);
        assert_eq!(tlv, vec![0x03, 0x04, 0x01, 0x00, 0xCC]);
    }

    /// A sender must not be able to emit a body its own decoder refuses: this
    /// is the one check that keeps encode and decode in agreement.
    #[test]
    fn an_invalid_body_is_refused_on_encode() {
        let mut out = vec![0xAA];
        let err = encode_envelope(
            &mut out,
            &Envelope {
                kind: 9,
                flags: 0,
                // tag 0x0201, length 10, no value.
                body: vec![0x01, 0x02, 0x0A, 0x00],
            },
        )
        .expect_err("not a TLV list");
        assert!(
            matches!(err, WireError::TlvValueTruncated { .. }),
            "{err:?}"
        );
        assert_eq!(out, vec![0xAA], "nothing appended");

        let mut out = Vec::new();
        let err = encode_envelope(
            &mut out,
            &Envelope {
                kind: 9,
                flags: 0,
                body: vec![0x01, 0x02],
            },
        )
        .expect_err("ends mid-header");
        assert!(
            matches!(err, WireError::TlvHeaderTruncated { .. }),
            "{err:?}"
        );
        assert!(out.is_empty());
    }

    /// A tag longer than a `u16` length cannot be encoded, and truncating it
    /// would produce a body that reads back as a different message.
    #[test]
    #[should_panic(expected = "exceeds the 65535-byte limit")]
    fn a_tlv_value_past_a_u16_is_a_programming_error() {
        put_tlv(&mut Vec::new(), 1, &vec![0u8; u16::MAX as usize + 1]);
    }

    fn frame_prefix(len: usize) -> Vec<u8> {
        (len as u32).to_le_bytes().to_vec()
    }

    /// The stream frame is the envelope plus a four-byte little-endian length.
    /// A reader that consumed the wrong number of bytes would misplace every
    /// later frame.
    #[test]
    fn a_control_frame_round_trips_and_reports_its_length() {
        let message = Envelope {
            kind: 0x0201,
            flags: FLAG_REQUEST,
            body: body_of(&[(0x0200, b"a body")]),
        };
        let envelope = encoded(&message);

        let mut frame = Vec::new();
        encode_control_frame(&mut frame, &envelope).expect("frames");
        assert_eq!(
            &frame[..CONTROL_FRAME_PREFIX_LEN],
            &frame_prefix(envelope.len())[..],
            "the prefix is the envelope length, little-endian"
        );
        assert_eq!(&frame[CONTROL_FRAME_PREFIX_LEN..], &envelope[..]);

        let (got, consumed) = decode_control_frame(&frame).expect("reads one frame");
        assert_eq!(got, envelope, "the envelope survives byte for byte");
        assert_eq!(consumed, frame.len());

        // A reader holding the next frame keeps it: only the first is consumed.
        let mut two = frame.clone();
        two.extend_from_slice(&frame);
        let (first, first_len) = decode_control_frame(&two).expect("the first frame");
        assert_eq!(first, envelope);
        assert_eq!(first_len, frame.len());
        let (second, second_len) =
            decode_control_frame(&two[first_len..]).expect("the second frame");
        assert_eq!(second, envelope);
        assert_eq!(first_len + second_len, two.len());
    }

    /// A zero-length frame names no envelope; accepting it would let a peer
    /// send an unbounded sequence of no-ops that a reader has to count.
    #[test]
    fn a_zero_length_control_frame_is_refused() {
        let zero = frame_prefix(0);
        assert_eq!(
            control_frame_len(&zero),
            Err(WireError::EmptyControlFrame {
                len: 0,
                need: ENVELOPE_HEADER_LEN
            })
        );
        assert_eq!(
            decode_control_frame(&zero),
            Err(WireError::EmptyControlFrame {
                len: 0,
                need: ENVELOPE_HEADER_LEN
            })
        );
        assert_eq!(
            encode_control_frame(&mut Vec::new(), &[]),
            Err(WireError::EmptyControlFrame {
                len: 0,
                need: ENVELOPE_HEADER_LEN
            }),
            "the sender side refuses it too"
        );
    }

    /// The frame ceiling is the envelope body ceiling plus the envelope header.
    /// One byte more must be refused before the reader allocates it.
    #[test]
    fn a_control_frame_over_the_limit_is_refused() {
        let over = MAX_CONTROL_FRAME_LEN + 1;
        let prefix = frame_prefix(over);
        assert_eq!(
            control_frame_len(&prefix),
            Err(WireError::ControlFrameTooLarge {
                len: over,
                max: MAX_CONTROL_FRAME_LEN
            })
        );
        assert_eq!(
            decode_control_frame(&prefix),
            Err(WireError::ControlFrameTooLarge {
                len: over,
                max: MAX_CONTROL_FRAME_LEN
            })
        );
        assert_eq!(
            encode_control_frame(&mut Vec::new(), &vec![0u8; over]),
            Err(WireError::ControlFrameTooLarge {
                len: over,
                max: MAX_CONTROL_FRAME_LEN
            }),
            "the sender cannot emit a frame the reader refuses"
        );
    }

    /// Exactly the ceiling is legal: the bound is inclusive, and an off-by-one
    /// would refuse the largest message the envelope allows.
    #[test]
    fn the_largest_control_frame_is_accepted() {
        let mut frame = frame_prefix(MAX_CONTROL_FRAME_LEN);
        frame.extend(std::iter::repeat_n(0u8, MAX_CONTROL_FRAME_LEN));
        let (payload, consumed) = decode_control_frame(&frame).expect("the ceiling is legal");
        assert_eq!(payload.len(), MAX_CONTROL_FRAME_LEN);
        assert_eq!(consumed, frame.len());
        assert_eq!(
            control_frame_len(&frame[..CONTROL_FRAME_PREFIX_LEN]),
            Ok(MAX_CONTROL_FRAME_LEN)
        );
    }

    /// A frame whose body has not arrived is a short read, not a frame that
    /// happens to be shorter.
    #[test]
    fn a_truncated_control_frame_is_refused() {
        let mut frame = frame_prefix(16);
        frame.extend_from_slice(&[0xAA; 4]);
        assert_eq!(
            decode_control_frame(&frame),
            Err(WireError::TruncatedControlFrame { len: 16, got: 4 })
        );
        assert_eq!(
            decode_control_frame(&[0u8; CONTROL_FRAME_PREFIX_LEN - 1]),
            Err(WireError::TruncatedControlFramePrefix {
                need: CONTROL_FRAME_PREFIX_LEN,
                got: CONTROL_FRAME_PREFIX_LEN - 1
            })
        );
    }
}
