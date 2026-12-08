//! Media datagrams: the fixed header every video and audio packet carries, and
//! the stream descriptors that describe the streams those packets belong to.
//!
//! # Why a fixed header, not a TLV list
//!
//! Media travels as datagrams, keyframes included, at 60 to 120 frames a second
//! and many packets a frame. A control-style TLV body would spend bytes on tag
//! and length per field on every one of them, so the base header is fixed and
//! compact: every field is at a known offset, all little-endian, and the whole
//! thing is [`MEDIA_HEADER_LEN`] bytes.
//!
//! ```text
//! [version u8][kind u8][flags u8][reserved u8]
//! [stream u16][frame u32][index u16][count u16][sent_us u64][ext_len u16]
//! [extensions: ext_len bytes of TLV list]
//! [payload]
//! ```
//!
//! The one variable part is the extension area, which carries only what changes
//! per packet. Codec, depth, chroma, resolution, FPS, bitrate and the FEC scheme
//! are negotiated once in a stream descriptor on the reliable control channel
//! and are never repeated here.
//!
//! # There is no reliable media stream
//!
//! Every frame, keyframe included, is a datagram sequence. A keyframe on a
//! reliable stream would head-of-line block the deltas behind it, and the
//! retransmit that a reliable stream would wait for is exactly the round trip a
//! real-time picture cannot afford. A lost keyframe is answered with a new
//! keyframe request, not a retransmit of its fragments.
//!
//! # Packet counts and FEC
//!
//! Each FEC group is cut into `K` data packets and protected by `R` repair
//! packets, so `packet_count` is that group's `K + R`, not the whole frame's.
//! The index split is the authority: indices `0..K` are data and `K..K+R` are
//! repair. `R = 0` is the normal case on a clean path and means the group is
//! unprotected. A frame too large for one group repeats this shape per group:
//! `packet_count`, `K` and `R` are group-local, while `frame_seq` and the
//! extension's `group_count` are shared by every group of the frame.
//!
//! [`FLAG_FEC_DATA`] and [`FLAG_FEC_REPAIR`] restate the split, but only as an
//! advisory hint so a reader can tell a data from a repair packet without
//! opening the extension. They cannot be authoritative: `K` lives in the
//! extension, which the header decoder never reads. A packet marked as both is
//! refused, because there is no correct half of the group to put it in; neither
//! flag being set is not a refusal, because the index decides.
//!
//! The per-frame FEC parameters travel in the [`FEC_EXT_TAG`] extension, which
//! is [`FEC_EXTENSION_LEN`] bytes of value ([`FEC_EXT_LEN`] with its TLV header)
//! and identical in value layout to a stream descriptor's FEC field. **A packet
//! without that extension is unprotected** — there is no inherited or implied
//! parity state, because a receiver that had to remember one would mis-repair
//! the first frame after a path change.
//!
//! A repair packet is the largest data payload plus the FEC module's
//! [`FEC_PREFIX_LEN`](super::fec::FEC_PREFIX_LEN) length prefix, and the fixed
//! header and the extension area come out of the same datagram budget. A sender
//! sizes its data payloads to
//!
//! ```text
//! payload_max = MAX_MEDIA_DATAGRAM_BYTES - MEDIA_HEADER_LEN - ext_len - FEC_PREFIX_LEN
//! ```
//!
//! With a [`FEC_EXT_TAG`] extension `ext_len` is [`FEC_EXT_LEN`] (16 bytes: the
//! 4-byte TLV header and the 12-byte value), so a protected packet's payload is
//! `1150 - 24 - 16 - 4 = 1106`, [`MAX_MEDIA_PAYLOAD_PROTECTED`]. Cutting data
//! packets to `budget - MEDIA_HEADER_LEN` alone, or leaving the extension out of
//! the subtraction, makes every repair datagram larger than the budget — and it
//! is dropped precisely under the loss it exists to repair.
//!
//! The budget is [`MAX_MEDIA_DATAGRAM_BYTES`], not the path MTU. QUIC's initial
//! path MTU is 1200 bytes and its own framing takes about 38 of them, so 1150
//! is what an application datagram may actually be before path MTU discovery
//! finds more room.
//!
//! # Stream descriptors
//!
//! A [`StreamDescriptor`] is a tagged union on the control channel: a video
//! descriptor, or an audio descriptor nested as one length-delimited TLV. Video
//! fields occupy `0x0220..=0x023F`; audio fields occupy `0x0200..=0x021F` and
//! are read inside the nested audio body, so the two blocks cannot collide even
//! though both are 16-bit tags. The discriminator and the nested-body wrapper
//! are the descriptor-scoped block `0x0260..=0x0261`; general control fields
//! start at `0x0262`, so a descriptor tag cannot be mistaken for one.
//!
//! A descriptor is carried as one length-delimited TLV value: its tags are
//! scoped to that value, so a caller must nest it rather than splicing its tags
//! flat into a message body where another module's field could sit beside it.
//!
//! The discriminator's byte is the same video/audio kind byte as the media
//! header's, so a descriptor and the packets it describes speak one vocabulary.
//!
//! # What this module refuses
//!
//! Zero stream id, a packet index at or past the frame's packet count, a packet
//! marked both data and repair, a version or kind byte the wire does not define,
//! an extension area that runs past the datagram or is not a TLV list, a FEC
//! extension that is not exactly twelve bytes or that describes no group (zero
//! scheme, data packets or group count; a group index at or past its count; more
//! than 256 shards), a nonzero reserved FEC group in a video descriptor, a video
//! descriptor whose FEC field names a group split (`group_count` other than one
//! or `group_index` other than zero), and a video descriptor that describes no
//! picture (zero width, height or FPS). Zero is refused wherever it names
//! nothing; an unknown nonzero codec or FEC scheme
//! id is carried through, because the wire's job is to move IDs and the session
//! layer's job is to decide which of them it implements.

use super::WireError;
use super::audio::{self, AudioStreamDescriptor};
use super::fec::{FEC_PREFIX_LEN, FecParams};
use super::ids::{SessionId, StreamId, WindowId};
use super::wire::{Tlv, find_tlv, put_tlv, read_tlvs, validate_tlvs};

/// The media wire version this build speaks.
///
/// Separate from the control channel's negotiated version: a media datagram has
/// no handshake of its own, so its header says which layout its bytes are.
pub const MEDIA_VERSION: u8 = 1;

/// The fixed base header: `4 + 2 + 4 + 2 + 2 + 8 + 2`.
///
/// Every media datagram starts with this many bytes, whatever its kind. A
/// sender subtracts it, the extension area it appends, and the FEC prefix from
/// the MTU; see the module docs for the exact budget.
pub const MEDIA_HEADER_LEN: usize = 24;

/// The largest media datagram Plan 2A sends, in bytes.
///
/// Not 1200. QUIC's initial path MTU is 1200 bytes and it is not raised until
/// path MTU discovery has measured the path, but a datagram the application
/// hands over is not the whole packet: the short header, the packet number, the
/// AEAD tag and the DATAGRAM frame's own header all come out of the same 1200
/// bytes first.
///
/// ```text
/// 1200  initial path MTU (QUIC's floor; noq does not probe higher first)
///  -38  short header, packet number, AEAD tag, DATAGRAM frame header
///  ---
/// 1162  bytes of datagram payload available before PMTUD
/// ```
///
/// A 1200-byte datagram is therefore refused with `SendDatagramError::TooLarge`
/// for the whole first stretch of a session — the stretch in which the client
/// sees its first keyframe. 1150 sits below the 1162 available, with a dozen
/// bytes of margin for a slightly larger frame header, and is the budget every
/// caller sizes to.
pub const MAX_MEDIA_DATAGRAM_BYTES: usize = 1150;

/// The largest video payload one unprotected datagram may carry.
///
/// The header is the whole subtraction while the packet carries no FEC
/// extension. A protected packet spends the FEC extension and the repair
/// packet's prefix from the same [`MAX_MEDIA_DATAGRAM_BYTES`] budget, so it is
/// limited to [`MAX_MEDIA_PAYLOAD_PROTECTED`] instead.
pub const MAX_MEDIA_PAYLOAD: usize = MAX_MEDIA_DATAGRAM_BYTES - MEDIA_HEADER_LEN;

/// The largest payload one FEC-protected datagram may carry.
///
/// A protected packet spends its fixed header, the [`FEC_EXT_LEN`]-byte FEC
/// extension and the FEC module's [`FEC_PREFIX_LEN`] shard prefix before any
/// payload:
///
/// ```text
/// 1150 - 24 - 16 - 4 = 1106
/// ```
///
/// A sender that cuts data packets to [`MAX_MEDIA_PAYLOAD`] while writing a
/// FEC extension produces repair datagrams over the path budget.
pub const MAX_MEDIA_PAYLOAD_PROTECTED: usize =
    MAX_MEDIA_DATAGRAM_BYTES - MEDIA_HEADER_LEN - FEC_EXT_LEN - FEC_PREFIX_LEN;

/// Which media stream a packet belongs to.
///
/// The numbers are the wire's: a descriptor carries the same byte, so the
/// discriminator and the header cannot disagree about what "video" means.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKind {
    /// A window's video.
    Video = 0,
    /// One encoded audio mix.
    Audio = 1,
}

impl MediaKind {
    /// The kind byte, or `None` for a value this wire does not define.
    pub fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Video),
            1 => Some(Self::Audio),
            _ => None,
        }
    }

    /// This kind's wire byte.
    pub fn to_byte(self) -> u8 {
        self as u8
    }
}

/// `flags` bit: this packet belongs to a keyframe.
pub const FLAG_KEYFRAME: u8 = 0x01;

/// `flags` bit: this packet is one of the frame's `K` data packets.
///
/// Advisory. The authority is the index split (`packet_index < K`), which a
/// reader gets from the FEC extension's `data_packets`; this bit only saves it
/// from reading the extension when it just needs the role. Never combined with
/// [`FLAG_FEC_REPAIR`]: a packet marked as both is refused.
pub const FLAG_FEC_DATA: u8 = 0x02;

/// `flags` bit: this packet is one of the frame's `R` repair packets.
///
/// Advisory, like [`FLAG_FEC_DATA`]: the index split is authoritative. Never
/// combined with [`FLAG_FEC_DATA`]; a header with both bits set is refused
/// rather than resolved, because there is no correct half of the group for it.
pub const FLAG_FEC_REPAIR: u8 = 0x04;

/// `flags` bit: the extension area is present.
///
/// Written by [`encode_media_header`] from `ext_len`, never taken from the
/// caller's `flags`: `ext_len` is what frames the extension bytes, and a flag
/// that could disagree with the length would be a second source of truth. On
/// decode `ext_len` stays authoritative and this bit is only a fast-path hint.
pub const FLAG_EXTENSION_PRESENT: u8 = 0x08;

/// The extension tag carrying this packet's [`FecParams`].
///
/// In the media-extension block (`0x8000..=0xFFFF`), which is per-packet and
/// never a control field. A packet without this tag is unprotected.
pub const FEC_EXT_TAG: u16 = 0x8000;

/// The FEC extension's value:
/// `scheme(2) + data(2) + repair(2) + group(4) + group_count(1) + group_index(1)`.
pub const FEC_EXTENSION_LEN: usize = 12;

/// The FEC extension's whole size in a datagram: the 4-byte TLV header plus the
/// [`FEC_EXTENSION_LEN`]-byte value.
///
/// A sender subtracts this from the path MTU along with [`MEDIA_HEADER_LEN`] and
/// the FEC module's [`FEC_PREFIX_LEN`](super::fec::FEC_PREFIX_LEN); see the
/// module docs for the budget. A protected datagram carries 16 bytes of
/// extension before its payload, and leaving them out of the subtraction is how
/// every protected packet ends up over the path MTU.
pub const FEC_EXT_LEN: usize = 4 + FEC_EXTENSION_LEN;

/// One media datagram's fixed header.
///
/// `packet_count` is `K + R` for the packet's own FEC group, and `packet_index`
/// is authoritative for the split: indices `0..K` are data and `K..K+R` are
/// repair. A frame split across groups has one `K + R` per group, named by the
/// FEC extension's `group_index`/`group_count`; `frame_seq` is shared. The
/// `FLAG_FEC_*` bits only restate the role; see the module docs. The header
/// alone does not say whether a packet is protected — that is the presence of a
/// [`FEC_EXT_TAG`] extension, not a field here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MediaHeader {
    /// [`MEDIA_VERSION`] for this build.
    pub version: u8,
    /// Video or audio.
    pub kind: MediaKind,
    /// A combination of the `FLAG_*` bits. `FLAG_FEC_DATA`/`FLAG_FEC_REPAIR`
    /// are advisory; the index split is authoritative.
    pub flags: u8,
    /// Reserved: carried verbatim and not interpreted by this version.
    pub reserved: u8,
    /// Which stream the packet belongs to. Never zero.
    pub stream_id: StreamId,
    /// The frame this packet belongs to, increasing within a stream.
    pub frame_seq: u32,
    /// Which of its group's `K + R` packets this is. Below `packet_count`.
    ///
    /// Authoritative for the role: `< K` is a data packet, `>= K` a repair
    /// packet, with `K` taken from the FEC extension.
    pub packet_index: u16,
    /// `K + R`: its group's data plus repair packet count. Never zero.
    pub packet_count: u16,
    /// When the sender handed the packet to the transport, in microseconds.
    pub sent_us: u64,
    /// Bytes of TLV extension after the header; zero when there are none.
    pub ext_len: u16,
}

impl MediaHeader {
    /// Whether this packet belongs to a keyframe.
    pub fn is_keyframe(&self) -> bool {
        self.flags & FLAG_KEYFRAME != 0
    }

    /// Whether the advisory repair bit is set.
    ///
    /// A hint only: the authoritative role is `packet_index >= K`. This does not
    /// read the FEC extension, so it cannot make the comparison.
    pub fn is_repair(&self) -> bool {
        self.flags & FLAG_FEC_REPAIR != 0
    }

    /// Whether the datagram carries an extension area.
    pub fn has_extensions(&self) -> bool {
        self.ext_len != 0
    }
}

/// Append one media header.
///
/// Writes exactly [`MEDIA_HEADER_LEN`] bytes and no extensions: the caller
/// appends its extension area and then the payload, and must have set `ext_len`
/// to the number of extension bytes it appends — this function cannot see them.
///
/// # Panics
///
/// A header with a zero `stream_id`, a `packet_index` at or past its
/// `packet_count`, or `FLAG_FEC_DATA` and `FLAG_FEC_REPAIR` set together, in
/// debug builds. All three are caller bugs: the decoder refuses such a header,
/// and this signature has no way to report it, so the invariant is checked
/// where it can be caught during development.
///
/// The extension-presence flag is derived from `ext_len` rather than trusted,
/// so the header this writes always agrees with itself.
pub fn encode_media_header(out: &mut Vec<u8>, header: &MediaHeader) {
    debug_assert!(
        header.stream_id != 0,
        "stream id 0 is not a stream; the decoder refuses it"
    );
    debug_assert!(
        header.flags & (FLAG_FEC_DATA | FLAG_FEC_REPAIR) != (FLAG_FEC_DATA | FLAG_FEC_REPAIR),
        "a packet cannot be both a data and a repair packet; the decoder refuses it"
    );
    debug_assert!(
        header.packet_index < header.packet_count,
        "packet index {} is not below the count {}; the decoder refuses it",
        header.packet_index,
        header.packet_count
    );

    // Derived, not trusted: `ext_len` frames the bytes and the flag only
    // summarises it, so the header this writes cannot contradict itself.
    let mut flags = header.flags & !FLAG_EXTENSION_PRESENT;
    if header.ext_len != 0 {
        flags |= FLAG_EXTENSION_PRESENT;
    }

    out.reserve(MEDIA_HEADER_LEN);
    out.push(header.version);
    out.push(header.kind.to_byte());
    out.push(flags);
    out.push(header.reserved);
    out.extend_from_slice(&header.stream_id.to_le_bytes());
    out.extend_from_slice(&header.frame_seq.to_le_bytes());
    out.extend_from_slice(&header.packet_index.to_le_bytes());
    out.extend_from_slice(&header.packet_count.to_le_bytes());
    out.extend_from_slice(&header.sent_us.to_le_bytes());
    out.extend_from_slice(&header.ext_len.to_le_bytes());
}

/// Read one media header from the front of a datagram.
///
/// Returns the header and the payload that follows the extension area, borrowed
/// from `buf` rather than copied. The extension area itself is validated as a
/// TLV list and then skipped: a caller that wants the FEC parameters slices
/// `buf[MEDIA_HEADER_LEN..MEDIA_HEADER_LEN + header.ext_len]` and reads it once.
///
/// # Errors
///
/// * [`WireError::TruncatedMediaHeader`] — shorter than the fixed header.
/// * [`WireError::BadMediaVersion`] — a version this build does not speak.
/// * [`WireError::UnknownMediaKind`] — a kind byte the wire does not define.
/// * [`WireError::ZeroStreamId`] — stream 0.
/// * [`WireError::PacketIndexPastCount`] — an index at or past the count,
///   which includes every index of a zero-count frame.
/// * [`WireError::TruncatedMediaExtension`] — `ext_len` reaches past the
///   datagram.
/// * Whatever [`validate_tlvs`] reports — the extension area is a TLV list, and
///   a malformed one is refused here rather than half-read by whichever field
///   reader asked for it.
pub fn decode_media_header(buf: &[u8]) -> Result<(MediaHeader, &[u8]), WireError> {
    if buf.len() < MEDIA_HEADER_LEN {
        return Err(WireError::TruncatedMediaHeader {
            need: MEDIA_HEADER_LEN,
            got: buf.len(),
        });
    }

    let version = buf[0];
    if version != MEDIA_VERSION {
        return Err(WireError::BadMediaVersion {
            version,
            expected: MEDIA_VERSION,
        });
    }
    let kind = MediaKind::from_byte(buf[1]).ok_or(WireError::UnknownMediaKind { kind: buf[1] })?;
    let flags = buf[2];
    if flags & (FLAG_FEC_DATA | FLAG_FEC_REPAIR) == (FLAG_FEC_DATA | FLAG_FEC_REPAIR) {
        return Err(WireError::ConflictingFecFlags { flags });
    }
    let reserved = buf[3];
    let stream_id = u16::from_le_bytes([buf[4], buf[5]]);
    if stream_id == 0 {
        return Err(WireError::ZeroStreamId);
    }
    let frame_seq = u32::from_le_bytes([buf[6], buf[7], buf[8], buf[9]]);
    let packet_index = u16::from_le_bytes([buf[10], buf[11]]);
    let packet_count = u16::from_le_bytes([buf[12], buf[13]]);
    if packet_index >= packet_count {
        return Err(WireError::PacketIndexPastCount {
            index: packet_index,
            count: packet_count,
        });
    }
    let sent_us = u64::from_le_bytes([
        buf[14], buf[15], buf[16], buf[17], buf[18], buf[19], buf[20], buf[21],
    ]);
    let ext_len = u16::from_le_bytes([buf[22], buf[23]]);

    let ext_end = MEDIA_HEADER_LEN + ext_len as usize;
    if ext_end > buf.len() {
        return Err(WireError::TruncatedMediaExtension {
            len: ext_len as usize,
            got: buf.len() - MEDIA_HEADER_LEN,
        });
    }
    // The shape, not the meaning: which tags are understood is the extension
    // reader's business, but the area must be a TLV list at all. Validated in
    // place, not collected: this runs once per datagram and has no use for the
    // entries, which the FEC reader re-reads for the one tag it wants.
    validate_tlvs(&buf[MEDIA_HEADER_LEN..ext_end])?;

    let header = MediaHeader {
        version,
        kind,
        flags,
        reserved,
        stream_id,
        frame_seq,
        packet_index,
        packet_count,
        sent_us,
        ext_len,
    };
    Ok((header, &buf[ext_end..]))
}

/// One decoded media datagram: its header, the extension area and the payload.
///
/// Borrowed from the datagram rather than copied, and the extension area is
/// left as bytes: a reader that wants the per-frame FEC parameters passes it to
/// [`read_tlvs`] and [`decode_fec_extension`], while a reader that only needs
/// to route the packet never allocates an extension list. `extensions` is
/// exactly `header.ext_len` bytes and `payload` starts immediately after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaDatagram<'a> {
    /// The fixed header every media datagram carries.
    pub header: MediaHeader,
    /// The TLV extension area, empty when `header.ext_len` is zero.
    pub extensions: &'a [u8],
    /// The payload after the extension area.
    pub payload: &'a [u8],
}

/// Read one media datagram into its header, extension area and payload.
///
/// The header is decoded and validated by [`decode_media_header`]; this adds
/// only the slice boundaries. The extension area is returned verbatim, so a
/// caller can hand it to the FEC reader without rebuilding a list.
///
/// # Errors
///
/// Every refusal of [`decode_media_header`].
pub fn decode_media_datagram(buf: &[u8]) -> Result<MediaDatagram<'_>, WireError> {
    let (header, payload) = decode_media_header(buf)?;
    let ext_end = MEDIA_HEADER_LEN + header.ext_len as usize;
    Ok(MediaDatagram {
        header,
        // `decode_media_header` refused any `ext_len` that reaches past the
        // datagram, so this range is inside `buf`.
        extensions: &buf[MEDIA_HEADER_LEN..ext_end],
        payload,
    })
}

/// Append a [`FEC_EXT_TAG`] extension carrying `fec` to an extension area.
///
/// Appends exactly [`FEC_EXT_LEN`] bytes: a four-byte TLV header plus the
/// [`FEC_EXTENSION_LEN`]-byte value. Set the header's `ext_len` to the extension
/// area's length after the last call, and subtract that length from the MTU —
/// see the module docs for the budget. The same value bytes are also the value
/// of a video descriptor's FEC field.
pub fn encode_fec_extension(out: &mut Vec<u8>, fec: &FecParams) {
    let start = out.len();
    put_tlv(out, FEC_EXT_TAG, &fec_value(fec));
    debug_assert_eq!(
        out.len() - start,
        FEC_EXT_LEN,
        "a FEC extension is its TLV header plus the fixed value"
    );
}

/// Read a [`FEC_EXT_TAG`] extension's value.
///
/// `value` is the TLV value, not the TLV: the tag and length are the TLV
/// reader's business. Exactly [`FEC_EXTENSION_LEN`] bytes.
///
/// # Errors
///
/// A value of any other length; a scheme, data-packet count or group count of
/// zero; a group index at or past its group count; and a group whose
/// `data + repair` exceeds the 256 shards Reed-Solomon addresses. An unknown
/// nonzero scheme id is carried through; whether this build implements it is
/// the session layer's refusal to make.
pub fn decode_fec_extension(value: &[u8]) -> Result<FecParams, WireError> {
    if value.len() != FEC_EXTENSION_LEN {
        return Err(WireError::BadFecExtensionLength {
            len: value.len(),
            expected: FEC_EXTENSION_LEN,
        });
    }

    let scheme_id = u16::from_le_bytes([value[0], value[1]]);
    let data_packets = u16::from_le_bytes([value[2], value[3]]);
    let repair_packets = u16::from_le_bytes([value[4], value[5]]);
    let group = u32::from_le_bytes([value[6], value[7], value[8], value[9]]);
    let group_count = value[10];
    let group_index = value[11];

    let fec = FecParams {
        scheme_id,
        data_packets,
        repair_packets,
        group,
        group_count,
        group_index,
    };
    validate_fec(&fec)?;
    Ok(fec)
}

/// `scheme(2) + data(2) + repair(2) + group(4) + group_count(1) + group_index(1)`,
/// the one encoding shared by the per-frame extension and a video descriptor's
/// FEC field.
fn fec_value(fec: &FecParams) -> [u8; FEC_EXTENSION_LEN] {
    let mut value = [0u8; FEC_EXTENSION_LEN];
    value[0..2].copy_from_slice(&fec.scheme_id.to_le_bytes());
    value[2..4].copy_from_slice(&fec.data_packets.to_le_bytes());
    value[4..6].copy_from_slice(&fec.repair_packets.to_le_bytes());
    value[6..10].copy_from_slice(&fec.group.to_le_bytes());
    value[10] = fec.group_count;
    value[11] = fec.group_index;
    value
}

/// Refuse an FEC group that names nothing or that the field cannot address.
///
/// Zero parity is legal — a group with no repair packets is an unprotected
/// frame — but zero scheme, zero data packets, or a zero group count describes
/// no group at all. A group index at or past the group count cannot be one
/// packet of that frame, and `data + repair` may not exceed the 256-shard
/// order of GF(2^8).
fn validate_fec(fec: &FecParams) -> Result<(), WireError> {
    if fec.scheme_id == 0 {
        return Err(WireError::ZeroMediaField {
            field: "fec scheme_id",
        });
    }
    if fec.data_packets == 0 {
        return Err(WireError::ZeroMediaField {
            field: "fec data_packets",
        });
    }
    if fec.group_count == 0 {
        return Err(WireError::ZeroMediaField {
            field: "fec group_count",
        });
    }
    if fec.group_index >= fec.group_count {
        return Err(WireError::FecGroupIndexPastCount {
            index: fec.group_index,
            count: fec.group_count,
        });
    }
    let shards = u32::from(fec.data_packets) + u32::from(fec.repair_packets);
    if shards > super::fec::MAX_SHARDS as u32 {
        return Err(WireError::FecGroupTooLarge {
            data: fec.data_packets,
            repair: fec.repair_packets,
        });
    }
    Ok(())
}

/// Refuse a descriptor FEC field that names one frame's group split.
///
/// A descriptor announces a ceiling — the largest `data_packets`/`repair_packets`
/// a frame may use — not a split. The `group_count`/`group_index` pair is
/// per frame and travels in each packet's [`FEC_EXT_TAG`] extension, so in a
/// descriptor it can only say one group at index zero. A sender that wrote a
/// different split is refused rather than normalized: it believes the field
/// means something the descriptor cannot carry, and guessing which group it
/// meant is how a receiver builds the wrong group around a packet.
fn check_descriptor_fec(fec: &FecParams) -> Result<(), WireError> {
    if fec.group_count != 1 || fec.group_index != 0 {
        return Err(WireError::DescriptorFecGroupSplit {
            index: fec.group_index,
            count: fec.group_count,
        });
    }
    Ok(())
}

/// A video descriptor's FEC field: the per-packet shape plus the descriptor's
/// one-group promise.
fn validate_descriptor_fec(fec: &FecParams) -> Result<(), WireError> {
    validate_fec(fec)?;
    check_descriptor_fec(fec)
}

/// Tag for a stream descriptor's kind discriminator: one byte, a [`MediaKind`].
///
/// The first of the two descriptor-wrapper tags (`0x0260..=0x0261`). They are
/// scoped: they only ever appear inside a stream descriptor's own
/// length-delimited TLV value, never in a control message body, so they cannot
/// be mistaken for the fields of the message carrying the descriptor. General
/// control fields start at `0x0262`.
pub const TAG_STREAM_DESCRIPTOR_KIND: u16 = 0x0260;

/// Tag wrapping a stream descriptor's nested audio body.
///
/// The value is the whole audio descriptor: a TLV list whose fields occupy
/// `0x0200..=0x021F`. Nesting is what scopes those tags; they are never spliced
/// flat into the outer body, and the wrapper is only read inside a descriptor
/// value like [`TAG_STREAM_DESCRIPTOR_KIND`].
pub const TAG_STREAM_DESCRIPTOR_AUDIO: u16 = 0x0261;

/// Tag for a video stream's stream id (`u16`).
pub const TAG_VIDEO_STREAM: u16 = 0x0220;
/// Tag for the window the stream shows (`u64`).
pub const TAG_VIDEO_WINDOW: u16 = 0x0221;
/// Tag for the encode session that produces the stream (`u64`).
pub const TAG_VIDEO_SESSION: u16 = 0x0222;
/// Tag for the codec id (`u16`), an id this build may not implement.
pub const TAG_VIDEO_CODEC: u16 = 0x0223;
/// Tag for the coded bit depth (`u8`).
pub const TAG_VIDEO_BIT_DEPTH: u16 = 0x0224;
/// Tag for the chroma format id (`u8`), opaque here.
pub const TAG_VIDEO_CHROMA: u16 = 0x0225;
/// Tag for the coded width (`u32`).
pub const TAG_VIDEO_WIDTH: u16 = 0x0226;
/// Tag for the coded height (`u32`).
pub const TAG_VIDEO_HEIGHT: u16 = 0x0227;
/// Tag for the frame rate (`u16`).
pub const TAG_VIDEO_FPS: u16 = 0x0228;
/// Tag for the bitrate target (`u32`).
pub const TAG_VIDEO_BITRATE: u16 = 0x0229;
/// Tag for the FEC parameters ([`FEC_EXTENSION_LEN`] bytes, same layout as the
/// per-frame extension's value).
pub const TAG_VIDEO_FEC: u16 = 0x022A;

/// One video stream: a window, a codec profile, and the FEC it was negotiated
/// with.
///
/// Codec and chroma are ids, not interpretations: nothing here knows what a
/// given codec id means, and a later codec is a new id with the same fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VideoStreamDescriptor {
    /// Which stream the packets name in their media header. Never zero.
    pub stream_id: StreamId,
    /// The host window this stream shows.
    pub window: WindowId,
    /// The host-side encode session that produces it.
    pub session_id: SessionId,
    /// The codec id; this build may not implement it.
    pub codec_id: u16,
    /// Bits per component: 8, 10, 12.
    pub bit_depth: u8,
    /// The chroma format id, opaque to the wire.
    pub chroma: u8,
    /// Coded width in pixels. Never zero.
    pub width: u32,
    /// Coded height in pixels. Never zero.
    pub height: u32,
    /// Frame rate. Never zero.
    pub fps: u16,
    /// Bitrate target; the one profile field that may move during a session.
    pub bitrate_kbps: u32,
    /// The FEC scheme and the maximum group size this stream may use.
    ///
    /// `group` is **reserved** here and must be zero: the group id is per frame,
    /// not a stream property, and travels in each packet's [`FEC_EXT_TAG`]
    /// extension. A descriptor carrying a group id is refused rather than
    /// ignored, because a sender that set one believes it means something.
    pub fec: FecParams,
}

/// What a stream descriptor describes: a video stream or an audio stream.
///
/// The audio branch carries the audio module's own descriptor, whose fields are
/// nested as one length-delimited TLV; the video branch's fields sit in this
/// body directly, in the video block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamDescriptor {
    /// A window's video.
    Video(VideoStreamDescriptor),
    /// One encoded audio mix.
    Audio(AudioStreamDescriptor),
}

/// Append one stream descriptor to `out` as a TLV list.
///
/// Appends the kind discriminator first, then the branch: video fields in the
/// video block, or one nested audio body.
///
/// # Errors
///
/// A zero video stream id, a video descriptor with no picture, an invalid FEC
/// field, a FEC field that names a group split, a nonzero reserved FEC group, a
/// nested audio descriptor the audio reader refuses, or an audio body too long
/// for one TLV. Every check runs before the first byte is appended, so a
/// refused descriptor leaves `out` untouched.
pub fn encode_stream_descriptor(
    out: &mut Vec<u8>,
    descriptor: &StreamDescriptor,
) -> Result<(), WireError> {
    match descriptor {
        StreamDescriptor::Video(video) => {
            // Everything is checked before the first byte: a refused descriptor
            // must not leave half a body that a caller sends by accident.
            validate_video(video)?;

            put_tlv(
                out,
                TAG_STREAM_DESCRIPTOR_KIND,
                &[MediaKind::Video.to_byte()],
            );
            put_tlv(out, TAG_VIDEO_STREAM, &video.stream_id.to_le_bytes());
            put_tlv(out, TAG_VIDEO_WINDOW, &video.window.to_le_bytes());
            put_tlv(out, TAG_VIDEO_SESSION, &video.session_id.to_le_bytes());
            put_tlv(out, TAG_VIDEO_CODEC, &video.codec_id.to_le_bytes());
            put_tlv(out, TAG_VIDEO_BIT_DEPTH, &[video.bit_depth]);
            put_tlv(out, TAG_VIDEO_CHROMA, &[video.chroma]);
            put_tlv(out, TAG_VIDEO_WIDTH, &video.width.to_le_bytes());
            put_tlv(out, TAG_VIDEO_HEIGHT, &video.height.to_le_bytes());
            put_tlv(out, TAG_VIDEO_FPS, &video.fps.to_le_bytes());
            put_tlv(out, TAG_VIDEO_BITRATE, &video.bitrate_kbps.to_le_bytes());
            put_tlv(out, TAG_VIDEO_FEC, &fec_value(&video.fec));
            Ok(())
        }
        StreamDescriptor::Audio(audio) => {
            // The audio reader owns its body, including its checks; build it in
            // scratch so a refusal appends nothing.
            let mut body = Vec::new();
            audio::encode_audio_descriptor(&mut body, audio)?;
            if body.len() > u16::MAX as usize {
                return Err(WireError::DescriptorTooLong {
                    len: body.len(),
                    max: u16::MAX as usize,
                });
            }

            put_tlv(
                out,
                TAG_STREAM_DESCRIPTOR_KIND,
                &[MediaKind::Audio.to_byte()],
            );
            put_tlv(out, TAG_STREAM_DESCRIPTOR_AUDIO, &body);
            Ok(())
        }
    }
}

/// Read one stream descriptor from a TLV body.
///
/// The discriminator decides which branch is read; tags of the other branch are
/// skipped like any tag this reader does not use. Unknown tags are skipped, so
/// a field a later peer adds is not a reason to refuse the stream.
///
/// # Errors
///
/// A missing or unknown discriminator, a missing or wrong-width required field,
/// a zero stream id, a video descriptor with no picture, a FEC field that names
/// a group split or a nonzero reserved FEC group, a malformed nested audio
/// body, and the audio reader's own refusals.
pub fn decode_stream_descriptor(buf: &[u8]) -> Result<StreamDescriptor, WireError> {
    let tlvs = read_tlvs(buf)?;

    let kind = fixed(&tlvs, TAG_STREAM_DESCRIPTOR_KIND, "kind", 1)?[0];
    match MediaKind::from_byte(kind) {
        Some(MediaKind::Video) => Ok(StreamDescriptor::Video(decode_video(&tlvs)?)),
        Some(MediaKind::Audio) => {
            let body = find_tlv(&tlvs, TAG_STREAM_DESCRIPTOR_AUDIO).ok_or(
                WireError::MissingDescriptorField {
                    field: "audio body",
                },
            )?;
            Ok(StreamDescriptor::Audio(audio::decode_audio_descriptor(
                body,
            )?))
        }
        None => Err(WireError::UnknownDescriptorKind { kind }),
    }
}

/// Check everything that must hold before a video descriptor is written.
fn validate_video(video: &VideoStreamDescriptor) -> Result<(), WireError> {
    if video.stream_id == 0 {
        return Err(WireError::ZeroStreamId);
    }
    check_picture(video.width, video.height, video.fps)?;
    validate_descriptor_fec(&video.fec)?;
    check_reserved_group(video.fec.group)
}

/// A descriptor's FEC group id is reserved: the group is per frame, not per
/// stream, and a value here would be read by a receiver as something it is not.
fn check_reserved_group(group: u32) -> Result<(), WireError> {
    if group != 0 {
        return Err(WireError::ReservedMediaField {
            field: "fec group",
            value: u64::from(group),
        });
    }
    Ok(())
}

/// A stream that describes no picture is not a profile anyone negotiated.
fn check_picture(width: u32, height: u32, fps: u16) -> Result<(), WireError> {
    if width == 0 {
        return Err(WireError::ZeroMediaField { field: "width" });
    }
    if height == 0 {
        return Err(WireError::ZeroMediaField { field: "height" });
    }
    if fps == 0 {
        return Err(WireError::ZeroMediaField { field: "fps" });
    }
    Ok(())
}

/// The video branch: fields flat in the descriptor body, in the video block.
fn decode_video(tlvs: &[Tlv<'_>]) -> Result<VideoStreamDescriptor, WireError> {
    let stream_id = u16_field(tlvs, TAG_VIDEO_STREAM, "stream_id")?;
    if stream_id == 0 {
        return Err(WireError::ZeroStreamId);
    }
    let width = u32_field(tlvs, TAG_VIDEO_WIDTH, "width")?;
    let height = u32_field(tlvs, TAG_VIDEO_HEIGHT, "height")?;
    let fps = u16_field(tlvs, TAG_VIDEO_FPS, "fps")?;
    check_picture(width, height, fps)?;

    let fec = decode_fec_extension(fixed(tlvs, TAG_VIDEO_FEC, "fec", FEC_EXTENSION_LEN)?)?;
    check_descriptor_fec(&fec)?;
    check_reserved_group(fec.group)?;

    Ok(VideoStreamDescriptor {
        stream_id,
        window: u64_field(tlvs, TAG_VIDEO_WINDOW, "window")?,
        session_id: u64_field(tlvs, TAG_VIDEO_SESSION, "session_id")?,
        codec_id: u16_field(tlvs, TAG_VIDEO_CODEC, "codec_id")?,
        bit_depth: u8_field(tlvs, TAG_VIDEO_BIT_DEPTH, "bit_depth")?,
        chroma: u8_field(tlvs, TAG_VIDEO_CHROMA, "chroma")?,
        width,
        height,
        fps,
        bitrate_kbps: u32_field(tlvs, TAG_VIDEO_BITRATE, "bitrate_kbps")?,
        fec,
    })
}

/// The value of a required fixed-width field.
fn fixed<'a>(
    tlvs: &[Tlv<'a>],
    tag: u16,
    field: &'static str,
    expected: usize,
) -> Result<&'a [u8], WireError> {
    let value = find_tlv(tlvs, tag).ok_or(WireError::MissingDescriptorField { field })?;
    if value.len() != expected {
        return Err(WireError::BadDescriptorFieldLength {
            field,
            len: value.len(),
            expected,
        });
    }
    Ok(value)
}

fn u8_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u8, WireError> {
    Ok(fixed(tlvs, tag, field, 1)?[0])
}

fn u16_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u16, WireError> {
    let value = fixed(tlvs, tag, field, 2)?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

fn u32_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u32, WireError> {
    let value = fixed(tlvs, tag, field, 4)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn u64_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u64, WireError> {
    let value = fixed(tlvs, tag, field, 8)?;
    Ok(u64::from_le_bytes([
        value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v4::audio::{CODEC_OPUS, ChannelLayout};
    use crate::v4::fec::{FEC_SCHEME_RS, MAX_SHARDS};
    use crate::v4::wire::{put_tlv, read_tlvs};

    fn sample_header() -> MediaHeader {
        MediaHeader {
            version: MEDIA_VERSION,
            kind: MediaKind::Video,
            flags: FLAG_KEYFRAME,
            reserved: 0,
            stream_id: 3,
            frame_seq: 0x1234_5678,
            packet_index: 2,
            packet_count: 5,
            sent_us: 1_700_000_000_000_000,
            ext_len: 0,
        }
    }

    fn packet(header: &MediaHeader, extensions: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        encode_media_header(&mut bytes, header);
        bytes.extend_from_slice(extensions);
        bytes.extend_from_slice(payload);
        bytes
    }

    fn sample_video() -> VideoStreamDescriptor {
        VideoStreamDescriptor {
            stream_id: 9,
            window: 0x0102_0304_0506_0708,
            session_id: 0x1122_3344_5566_7788,
            codec_id: 7,
            bit_depth: 10,
            chroma: 1,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20_000,
            fec: FecParams {
                scheme_id: FEC_SCHEME_RS,
                data_packets: 24,
                repair_packets: 4,
                // Reserved in a descriptor: the group id is per frame and lives
                // in each packet's extension, never in the stream's profile.
                group: 0,
                // The descriptor announces a ceiling, not a split: one group.
                group_count: 1,
                group_index: 0,
            },
        }
    }

    fn sample_audio() -> AudioStreamDescriptor {
        AudioStreamDescriptor {
            stream_id: 11,
            codec_id: CODEC_OPUS,
            sample_rate: 48_000,
            channels: 2,
            layout: ChannelLayout::Stereo,
            frame_duration_us: 20_000,
            config: vec![0x01, 0x00, 0x02],
            fec: vec![0x01, 0x0A],
        }
    }

    fn encoded_descriptor(descriptor: &StreamDescriptor) -> Vec<u8> {
        let mut body = Vec::new();
        encode_stream_descriptor(&mut body, descriptor).expect("descriptor encodes");
        body
    }

    /// The offset of a TLV value inside a flat body, for forging a field.
    fn value_offset(body: &[u8], tag: u16) -> usize {
        let mut pos = 0;
        while pos + 4 <= body.len() {
            let found = u16::from_le_bytes([body[pos], body[pos + 1]]);
            let len = u16::from_le_bytes([body[pos + 2], body[pos + 3]]) as usize;
            if found == tag {
                return pos + 4;
            }
            pos += 4 + len;
        }
        panic!("tag {tag:#06x} is not in the body");
    }

    fn overwrite_u16(body: &mut [u8], tag: u16, value: u16) {
        let at = value_offset(body, tag);
        body[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn the_plan_2a_datagram_budget_fits_the_initial_quic_mtu() {
        assert_eq!(MEDIA_HEADER_LEN, 24);
        assert_eq!(MAX_MEDIA_DATAGRAM_BYTES, 1150);
        assert_eq!(
            MAX_MEDIA_PAYLOAD + MEDIA_HEADER_LEN,
            MAX_MEDIA_DATAGRAM_BYTES,
            "the payload is the budget less the fixed header"
        );
        assert_eq!(MAX_MEDIA_PAYLOAD, 1126);
        // A protected packet also spends the FEC extension and the shard
        // prefix from the same budget: 1150 - 24 - 16 - 4 = 1106.
        assert_eq!(FEC_EXT_LEN, 16);
        assert_eq!(MAX_MEDIA_PAYLOAD_PROTECTED, 1106);
        assert_eq!(
            MAX_MEDIA_PAYLOAD_PROTECTED + MEDIA_HEADER_LEN + FEC_EXT_LEN + FEC_PREFIX_LEN,
            MAX_MEDIA_DATAGRAM_BYTES
        );
        // 1150 leaves 12 bytes under the ~1162 a 1200-byte initial path MTU
        // can carry, and 50 under the MTU itself.
        assert_eq!(1162 - MAX_MEDIA_DATAGRAM_BYTES, 12);
        assert_eq!(1200 - MAX_MEDIA_DATAGRAM_BYTES, 50);
    }

    #[test]
    fn a_media_header_round_trips_without_extensions() {
        let header = sample_header();
        let payload = b"a slice of a frame";
        let mut datagram = Vec::new();
        encode_media_header(&mut datagram, &header);
        assert_eq!(
            datagram.len(),
            MEDIA_HEADER_LEN,
            "the header is exactly the fixed length"
        );
        assert_eq!(MEDIA_HEADER_LEN, 24, "the documented layout is 24 bytes");
        datagram.extend_from_slice(payload);

        let (decoded, rest) = decode_media_header(&datagram).expect("header decodes");
        assert_eq!(decoded, header, "every field survives the round trip");
        assert_eq!(rest, payload, "the payload starts right after the header");
        assert_eq!(
            rest.as_ptr(),
            datagram[MEDIA_HEADER_LEN..].as_ptr(),
            "the payload is borrowed from the datagram, not copied"
        );

        // The layout itself, field by field: a reader that guessed an offset or
        // a byte order would still pass a round trip, but not this.
        assert_eq!(
            &datagram[..4],
            &[MEDIA_VERSION, MediaKind::Video.to_byte(), FLAG_KEYFRAME, 0]
        );
        assert_eq!(&datagram[4..6], &3u16.to_le_bytes());
        assert_eq!(&datagram[6..10], &0x1234_5678u32.to_le_bytes());
        assert_eq!(&datagram[10..12], &2u16.to_le_bytes());
        assert_eq!(&datagram[12..14], &5u16.to_le_bytes());
        assert_eq!(&datagram[14..22], &1_700_000_000_000_000u64.to_le_bytes());
        assert_eq!(&datagram[22..24], &0u16.to_le_bytes());
    }

    #[test]
    fn a_media_datagram_separates_the_extension_area_from_the_payload() {
        let fec = FecParams {
            scheme_id: FEC_SCHEME_RS,
            data_packets: 4,
            repair_packets: 1,
            group: 7,
            group_count: 2,
            group_index: 1,
        };
        let mut extensions = Vec::new();
        encode_fec_extension(&mut extensions, &fec);
        let header = MediaHeader {
            ext_len: extensions.len() as u16,
            ..sample_header()
        };
        let datagram = packet(&header, &extensions, b"payload");

        let decoded = decode_media_datagram(&datagram).expect("datagram decodes");
        let mut expected = header;
        // The encoder derives the extension-presence flag from `ext_len`.
        expected.flags |= FLAG_EXTENSION_PRESENT;
        assert_eq!(decoded.header, expected, "the header survives whole");
        assert_eq!(
            decoded.extensions,
            &extensions[..],
            "the extension area is not payload"
        );
        assert_eq!(decoded.payload, b"payload");
        let tlvs = read_tlvs(decoded.extensions).expect("the area is a TLV list");
        let value = find_tlv(&tlvs, FEC_EXT_TAG).expect("the FEC extension is present");
        assert_eq!(
            decode_fec_extension(value).expect("the FEC value parses"),
            fec
        );

        // A datagram without extensions still has a well-defined empty area.
        let plain = packet(&sample_header(), &[], b"payload");
        let decoded = decode_media_datagram(&plain).expect("datagram decodes");
        assert!(decoded.extensions.is_empty());
        assert_eq!(decoded.payload, b"payload");
    }

    #[test]
    fn a_media_header_carries_extension_bytes() {
        // Two extensions this module does not interpret: a capture timestamp
        // and a field from a later version. Both are the extension reader's
        // business, and both must survive untouched.
        let mut extensions = Vec::new();
        put_tlv(&mut extensions, 0x8001, &7u64.to_le_bytes());
        put_tlv(&mut extensions, 0x8002, &[0xAA, 0xBB]);

        // The caller does not set FLAG_EXTENSION_PRESENT: the encoder derives
        // it from ext_len, so the header cannot say "no extension" while
        // carrying one.
        let header = MediaHeader {
            flags: FLAG_KEYFRAME,
            ext_len: extensions.len() as u16,
            ..sample_header()
        };
        let datagram = packet(&header, &extensions, b"payload");

        let (decoded, payload) = decode_media_header(&datagram).expect("header decodes");
        assert_eq!(payload, b"payload", "the extension area is not payload");
        assert_eq!(decoded.ext_len as usize, extensions.len());
        assert!(decoded.has_extensions());
        assert!(
            decoded.flags & FLAG_EXTENSION_PRESENT != 0,
            "the encoder derives the presence bit from ext_len"
        );

        let start = MEDIA_HEADER_LEN;
        let end = start + decoded.ext_len as usize;
        assert_eq!(&datagram[start..end], &extensions[..]);
        let tlvs = read_tlvs(&datagram[start..end]).expect("the extension area is a TLV list");
        assert_eq!(tlvs.len(), 2, "no extension is dropped for being unknown");
        assert_eq!(
            find_tlv(&tlvs, 0x8001),
            Some(&7u64.to_le_bytes()[..]),
            "an extension this build does not read is carried byte for byte"
        );

        // The other direction: a caller that sets the presence bit without
        // appending an extension area gets a header that does not claim one.
        let stale = MediaHeader {
            flags: FLAG_KEYFRAME | FLAG_EXTENSION_PRESENT,
            ext_len: 0,
            ..sample_header()
        };
        let datagram = packet(&stale, &[], b"");
        let (decoded, _) = decode_media_header(&datagram).expect("header decodes");
        assert_eq!(
            decoded.flags & FLAG_EXTENSION_PRESENT,
            0,
            "ext_len is the authority, and the encoder clears a stale bit"
        );
        assert!(!decoded.has_extensions());
    }

    #[test]
    fn a_media_header_carries_per_frame_fec_params() {
        let fec = FecParams {
            scheme_id: FEC_SCHEME_RS,
            data_packets: 6,
            repair_packets: 2,
            group: 0xDEAD_BEEF,
            group_count: 3,
            group_index: 2,
        };
        let mut extensions = Vec::new();
        encode_fec_extension(&mut extensions, &fec);
        assert_eq!(extensions.len(), FEC_EXT_LEN);
        assert_eq!(FEC_EXT_LEN, 16, "a TLV header plus the twelve-byte value");
        // The budget the module docs state, pinned: a protected datagram spends
        // the header and the extension before its payload, and the repair
        // packet adds the FEC prefix on top of that.
        assert_eq!(MEDIA_HEADER_LEN + FEC_EXT_LEN, 24 + 16);
        assert_eq!(MEDIA_HEADER_LEN + FEC_EXT_LEN + FEC_PREFIX_LEN, 44);
        assert_eq!(
            &extensions[..4],
            &[0x00, 0x80, 0x0C, 0x00],
            "tag 0x8000 little-endian, then a 12-byte value"
        );

        // The last two packets of an 8-packet protected frame: K = 6, R = 2.
        let header = MediaHeader {
            flags: FLAG_FEC_REPAIR,
            packet_index: 7,
            packet_count: 8,
            ext_len: extensions.len() as u16,
            ..sample_header()
        };
        assert_eq!(
            header.packet_count,
            fec.data_packets + fec.repair_packets,
            "packet_count is K + R"
        );
        let datagram = packet(&header, &extensions, b"repair");

        let (decoded, payload) = decode_media_header(&datagram).expect("header decodes");
        assert_eq!(payload, b"repair");
        assert!(decoded.is_repair());
        let start = MEDIA_HEADER_LEN;
        let end = start + decoded.ext_len as usize;
        let tlvs = read_tlvs(&datagram[start..end]).expect("TLV list");
        let value = find_tlv(&tlvs, FEC_EXT_TAG).expect("the FEC extension is present");
        assert_eq!(decode_fec_extension(value).expect("parses"), fec);

        // Without the FEC tag a packet is unprotected: the absence is the whole
        // statement, so a header with some other extension has no FEC params.
        let mut other = Vec::new();
        put_tlv(&mut other, 0x8001, &[0x01]);
        let plain = MediaHeader {
            ext_len: other.len() as u16,
            ..sample_header()
        };
        let datagram = packet(&plain, &other, b"");
        let (decoded, _) = decode_media_header(&datagram).expect("header decodes");
        let start = MEDIA_HEADER_LEN;
        let end = start + decoded.ext_len as usize;
        let tlvs = read_tlvs(&datagram[start..end]).expect("TLV list");
        assert!(
            find_tlv(&tlvs, FEC_EXT_TAG).is_none(),
            "no FEC_EXT_TAG means unprotected, not inherited parity"
        );
    }

    #[test]
    fn a_video_and_audio_descriptor_round_trip() {
        // Video: fields flat in the descriptor body, inside the video block.
        let video = sample_video();
        let video_body = encoded_descriptor(&StreamDescriptor::Video(video));
        let video_tlvs = read_tlvs(&video_body).expect("TLV list");
        assert_eq!(
            find_tlv(&video_tlvs, TAG_STREAM_DESCRIPTOR_KIND),
            Some(&[MediaKind::Video.to_byte()][..]),
            "the discriminator names video"
        );
        for tlv in &video_tlvs {
            if tlv.tag == TAG_STREAM_DESCRIPTOR_KIND {
                continue;
            }
            assert!(
                (0x0220..=0x023F).contains(&tlv.tag),
                "video field {:#06x} is outside the video block",
                tlv.tag
            );
        }
        assert_eq!(
            find_tlv(&video_tlvs, TAG_VIDEO_FEC)
                .expect("FEC is present")
                .len(),
            FEC_EXTENSION_LEN,
            "the descriptor FEC field is the same twelve-byte value"
        );
        assert_eq!(
            &find_tlv(&video_tlvs, TAG_VIDEO_FEC).expect("FEC is present")[10..12],
            &[1, 0],
            "a descriptor describes one whole group, not a split"
        );
        assert_eq!(
            decode_stream_descriptor(&video_body).expect("decodes"),
            StreamDescriptor::Video(video)
        );

        // Audio: one nested, length-delimited body whose inner tags are the
        // audio block's.
        let audio = sample_audio();
        let audio_body = encoded_descriptor(&StreamDescriptor::Audio(audio.clone()));
        let audio_tlvs = read_tlvs(&audio_body).expect("TLV list");
        assert_eq!(
            find_tlv(&audio_tlvs, TAG_STREAM_DESCRIPTOR_KIND),
            Some(&[MediaKind::Audio.to_byte()][..])
        );
        let nested = find_tlv(&audio_tlvs, TAG_STREAM_DESCRIPTOR_AUDIO)
            .expect("the audio body is nested as one TLV");
        for tlv in read_tlvs(nested).expect("the nested body is a TLV list") {
            assert!(
                (0x0200..=0x021F).contains(&tlv.tag),
                "audio field {:#06x} is outside the audio block",
                tlv.tag
            );
        }
        assert_eq!(
            audio::decode_audio_descriptor(nested).expect("the nested body stands alone"),
            audio
        );
        assert_eq!(
            decode_stream_descriptor(&audio_body).expect("decodes"),
            StreamDescriptor::Audio(audio)
        );

        // The two branches are distinguished, not guessed from which fields
        // happen to be present.
        assert_ne!(video_body, audio_body);
        assert_eq!(
            video_body[..2],
            audio_body[..2],
            "both begin with the same discriminator tag"
        );
        assert_ne!(
            video_body[value_offset(&video_body, TAG_STREAM_DESCRIPTOR_KIND)],
            audio_body[value_offset(&audio_body, TAG_STREAM_DESCRIPTOR_KIND)]
        );
    }

    #[test]
    fn a_header_with_a_packet_index_past_the_count_is_refused() {
        let valid = packet(&sample_header(), &[], b"");
        assert!(
            decode_media_header(&valid).is_ok(),
            "index 2 of 5 is a packet"
        );

        // At the count, and past it: the last index is count - 1.
        for (index, count) in [(5u16, 5u16), (6, 5), (u16::MAX, 1)] {
            let mut forged = valid.clone();
            forged[10..12].copy_from_slice(&index.to_le_bytes());
            forged[12..14].copy_from_slice(&count.to_le_bytes());
            assert_eq!(
                decode_media_header(&forged),
                Err(WireError::PacketIndexPastCount { index, count }),
                "index {index} of {count}"
            );
        }

        // A frame with no packets is not a frame: every index is past its end.
        let mut empty = valid.clone();
        empty[12..14].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            decode_media_header(&empty),
            Err(WireError::PacketIndexPastCount { index: 2, count: 0 })
        );
    }

    #[test]
    fn a_zero_stream_id_is_refused() {
        let mut forged = packet(&sample_header(), &[], b"");
        forged[4..6].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            decode_media_header(&forged),
            Err(WireError::ZeroStreamId),
            "stream 0 names no stream"
        );

        // The same rule in a video descriptor, on both sides of the wire.
        let mut video = sample_video();
        video.stream_id = 0;
        let mut body = Vec::new();
        let err = encode_stream_descriptor(&mut body, &StreamDescriptor::Video(video))
            .expect_err("must refuse");
        assert_eq!(err, WireError::ZeroStreamId);
        assert!(
            body.is_empty(),
            "a refused descriptor must not leave bytes behind"
        );

        let mut forged = encoded_descriptor(&StreamDescriptor::Video(sample_video()));
        overwrite_u16(&mut forged, TAG_VIDEO_STREAM, 0);
        assert_eq!(
            decode_stream_descriptor(&forged),
            Err(WireError::ZeroStreamId)
        );
    }

    #[test]
    fn a_truncated_header_or_extension_is_refused() {
        let datagram = packet(&sample_header(), &[], b"payload");
        for cut in 0..MEDIA_HEADER_LEN {
            assert_eq!(
                decode_media_header(&datagram[..cut]),
                Err(WireError::TruncatedMediaHeader {
                    need: MEDIA_HEADER_LEN,
                    got: cut,
                }),
                "{cut} bytes is not a header"
            );
        }

        // The extension length reaches past the datagram.
        let header = MediaHeader {
            ext_len: 10,
            ..sample_header()
        };
        let short = packet(&header, &[0x00, 0x80, 0x02, 0x00], b"");
        assert_eq!(
            decode_media_header(&short),
            Err(WireError::TruncatedMediaExtension { len: 10, got: 4 })
        );

        // The extension area is a TLV list, not opaque bytes: a body cut short
        // is refused at the framing boundary rather than half-read later.
        let broken = MediaHeader {
            ext_len: 3,
            ..sample_header()
        };
        let datagram = packet(&broken, &[0x00, 0x80, 0x00], b"");
        assert!(
            matches!(
                decode_media_header(&datagram),
                Err(WireError::TlvHeaderTruncated { .. })
            ),
            "three bytes is not a TLV"
        );
    }

    #[test]
    fn an_unknown_media_version_or_kind_is_refused() {
        let valid = packet(&sample_header(), &[], b"");

        let mut other_version = valid.clone();
        other_version[0] = MEDIA_VERSION + 1;
        assert_eq!(
            decode_media_header(&other_version),
            Err(WireError::BadMediaVersion {
                version: MEDIA_VERSION + 1,
                expected: MEDIA_VERSION,
            })
        );

        let mut other_kind = valid.clone();
        other_kind[1] = 2;
        assert_eq!(
            decode_media_header(&other_kind),
            Err(WireError::UnknownMediaKind { kind: 2 })
        );

        // A descriptor kind this build does not know fails explicitly; it is
        // never mapped onto video or audio.
        let mut forged = encoded_descriptor(&StreamDescriptor::Video(sample_video()));
        let at = value_offset(&forged, TAG_STREAM_DESCRIPTOR_KIND);
        forged[at] = 2;
        assert_eq!(
            decode_stream_descriptor(&forged),
            Err(WireError::UnknownDescriptorKind { kind: 2 })
        );

        // And a body without a discriminator is not a descriptor.
        let mut headless = Vec::new();
        put_tlv(&mut headless, TAG_VIDEO_STREAM, &9u16.to_le_bytes());
        assert_eq!(
            decode_stream_descriptor(&headless),
            Err(WireError::MissingDescriptorField { field: "kind" })
        );
    }

    #[test]
    fn a_fec_extension_must_be_exactly_twelve_bytes() {
        for len in [0usize, 1, 9, 10, 11, 13, 14] {
            assert_eq!(
                decode_fec_extension(&vec![0u8; len]),
                Err(WireError::BadFecExtensionLength {
                    len,
                    expected: FEC_EXTENSION_LEN,
                }),
                "{len} bytes"
            );
        }

        let mut value = [0u8; FEC_EXTENSION_LEN];
        // One group is the smallest frame that names a group at all.
        value[10] = 1;

        // Scheme 0 names no scheme, and a group of no data packets repairs
        // nothing; both are structural zeros, refused here rather than left to
        // a session that would have to guess.
        value[0..2].copy_from_slice(&0u16.to_le_bytes());
        value[2..4].copy_from_slice(&6u16.to_le_bytes());
        value[4..6].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(
            decode_fec_extension(&value),
            Err(WireError::ZeroMediaField {
                field: "fec scheme_id"
            })
        );

        value[0..2].copy_from_slice(&FEC_SCHEME_RS.to_le_bytes());
        value[2..4].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            decode_fec_extension(&value),
            Err(WireError::ZeroMediaField {
                field: "fec data_packets"
            })
        );

        // Zero parity is legal: a descriptor may name a group with no repair
        // packets, and a packet that carries that extension recovers nothing.
        value[2..4].copy_from_slice(&6u16.to_le_bytes());
        value[4..6].copy_from_slice(&0u16.to_le_bytes());
        let fec = decode_fec_extension(&value).expect("zero parity is a legal group");
        assert_eq!(fec.repair_packets, 0);
        assert_eq!(fec.group_count, 1);
        assert_eq!(fec.group_index, 0);

        // An unknown nonzero scheme is carried through: the wire moves ids,
        // the session decides which it implements.
        value[0..2].copy_from_slice(&0x4242u16.to_le_bytes());
        let fec = decode_fec_extension(&value).expect("unknown schemes are carried");
        assert_eq!(fec.scheme_id, 0x4242);
    }

    #[test]
    fn a_fec_extension_refuses_an_impossible_group() {
        assert_eq!(MAX_SHARDS, 256, "the field's order, pinned");
        let valid = FecParams {
            scheme_id: FEC_SCHEME_RS,
            data_packets: 4,
            repair_packets: 1,
            group: 0,
            group_count: 2,
            group_index: 1,
        };
        let mut value = fec_value(&valid);
        assert_eq!(decode_fec_extension(&value), Ok(valid));

        // A frame with no groups has no packets to place.
        value[10] = 0;
        assert_eq!(
            decode_fec_extension(&value),
            Err(WireError::ZeroMediaField {
                field: "fec group_count"
            })
        );

        // The last legal index is count - 1.
        value[10] = 2;
        value[11] = 2;
        assert_eq!(
            decode_fec_extension(&value),
            Err(WireError::FecGroupIndexPastCount { index: 2, count: 2 })
        );
        value[11] = 3;
        assert_eq!(
            decode_fec_extension(&value),
            Err(WireError::FecGroupIndexPastCount { index: 3, count: 2 })
        );

        // 224 data + 32 repair is exactly the 256-shard field; one more
        // repair packet is not addressable.
        value[11] = 1;
        value[2..4].copy_from_slice(&224u16.to_le_bytes());
        value[4..6].copy_from_slice(&32u16.to_le_bytes());
        assert!(
            decode_fec_extension(&value).is_ok(),
            "a full 256-shard group is legal"
        );
        value[4..6].copy_from_slice(&33u16.to_le_bytes());
        assert_eq!(
            decode_fec_extension(&value),
            Err(WireError::FecGroupTooLarge {
                data: 224,
                repair: 33
            })
        );
    }

    #[test]
    fn a_video_descriptor_refuses_a_group_that_names_no_group() {
        let mut video = sample_video();
        video.fec.group_count = 0;
        let mut body = Vec::new();
        assert_eq!(
            encode_stream_descriptor(&mut body, &StreamDescriptor::Video(video)),
            Err(WireError::ZeroMediaField {
                field: "fec group_count"
            })
        );
        assert!(body.is_empty(), "a refused descriptor appends nothing");

        // From bytes: a descriptor FEC field whose index is past its count.
        let mut forged = encoded_descriptor(&StreamDescriptor::Video(sample_video()));
        let at = value_offset(&forged, TAG_VIDEO_FEC) + 11;
        forged[at] = 1;
        assert_eq!(
            decode_stream_descriptor(&forged),
            Err(WireError::FecGroupIndexPastCount { index: 1, count: 1 })
        );
    }

    #[test]
    fn a_video_descriptor_fec_field_is_pinned_to_one_group() {
        // A descriptor announces a ceiling, not a frame's split: group 0 of 1
        // is the only value it can carry. Anything else is refused in encode
        // rather than normalized.
        for (count, index) in [(2u8, 0u8), (2, 1), (3, 2)] {
            let mut video = sample_video();
            video.fec.group_count = count;
            video.fec.group_index = index;
            let mut body = Vec::new();
            assert_eq!(
                encode_stream_descriptor(&mut body, &StreamDescriptor::Video(video)),
                Err(WireError::DescriptorFecGroupSplit { index, count }),
                "encode refuses a descriptor naming group {index} of {count}"
            );
            assert!(body.is_empty(), "a refused descriptor appends nothing");
        }

        // Decode refuses the same bytes a peer could send. One forged field at
        // a time proves the check is not only reading the index.
        let mut forged = encoded_descriptor(&StreamDescriptor::Video(sample_video()));
        let fec_at = value_offset(&forged, TAG_VIDEO_FEC);
        forged[fec_at + 10] = 2;
        assert_eq!(
            decode_stream_descriptor(&forged),
            Err(WireError::DescriptorFecGroupSplit { index: 0, count: 2 })
        );

        let mut forged = encoded_descriptor(&StreamDescriptor::Video(sample_video()));
        let fec_at = value_offset(&forged, TAG_VIDEO_FEC);
        forged[fec_at + 10] = 2;
        forged[fec_at + 11] = 1;
        assert_eq!(
            decode_stream_descriptor(&forged),
            Err(WireError::DescriptorFecGroupSplit { index: 1, count: 2 })
        );

        // The per-packet extension keeps allowing a split: this pin belongs to
        // the descriptor, and `a_fec_extension_refuses_an_impossible_group`
        // still decodes group 1 of 2 there.
    }

    #[test]
    fn a_video_descriptor_with_no_picture_is_refused() {
        for field in ["width", "height", "fps"] {
            let mut video = sample_video();
            match field {
                "width" => video.width = 0,
                "height" => video.height = 0,
                _ => video.fps = 0,
            }
            let mut body = Vec::new();
            assert_eq!(
                encode_stream_descriptor(&mut body, &StreamDescriptor::Video(video)),
                Err(WireError::ZeroMediaField { field }),
                "a stream that describes no picture is not negotiated"
            );
            assert!(body.is_empty());
        }

        // Decode refuses the same values, from bytes a peer sent.
        let mut forged = encoded_descriptor(&StreamDescriptor::Video(sample_video()));
        let at = value_offset(&forged, TAG_VIDEO_WIDTH);
        forged[at..at + 4].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            decode_stream_descriptor(&forged),
            Err(WireError::ZeroMediaField { field: "width" })
        );
    }

    #[test]
    fn a_packet_marked_both_data_and_repair_is_refused() {
        let both = FLAG_FEC_DATA | FLAG_FEC_REPAIR;
        let mut forged = packet(&sample_header(), &[], b"");
        forged[2] = both;
        assert_eq!(
            decode_media_header(&forged),
            Err(WireError::ConflictingFecFlags { flags: both }),
            "a packet cannot be in both halves of its FEC group"
        );

        // Either role alone is legal. A repair bit on an index below K is not
        // refused: K lives in the FEC extension, which the header decoder does
        // not read, and the index split is the authority anyway.
        for flags in [
            FLAG_FEC_DATA,
            FLAG_FEC_REPAIR,
            FLAG_KEYFRAME | FLAG_FEC_DATA,
        ] {
            let mut accepted = packet(&sample_header(), &[], b"");
            accepted[2] = flags;
            let (header, _) = decode_media_header(&accepted).expect("a single role is legal");
            assert_eq!(header.flags, flags);
        }
    }

    #[test]
    fn a_video_descriptor_reserves_the_fec_group() {
        let mut video = sample_video();
        video.fec.group = 7;
        let mut body = Vec::new();
        assert_eq!(
            encode_stream_descriptor(&mut body, &StreamDescriptor::Video(video)),
            Err(WireError::ReservedMediaField {
                field: "fec group",
                value: 7,
            }),
            "the group id is per frame, not a stream profile field"
        );
        assert!(body.is_empty());

        // The same value forged into the descriptor's FEC field, from bytes.
        let mut forged = encoded_descriptor(&StreamDescriptor::Video(sample_video()));
        let at = value_offset(&forged, TAG_VIDEO_FEC) + 6;
        forged[at..at + 4].copy_from_slice(&7u32.to_le_bytes());
        assert_eq!(
            decode_stream_descriptor(&forged),
            Err(WireError::ReservedMediaField {
                field: "fec group",
                value: 7,
            })
        );
    }

    #[test]
    fn an_extension_area_is_checked_as_a_tlv_list() {
        // A length that runs past the extension area: the header is fine, the
        // payload is fine, and the area is still not a TLV list.
        let header = MediaHeader {
            ext_len: 4,
            ..sample_header()
        };
        let datagram = packet(&header, &[0x00, 0x80, 0x0A, 0x00], b"payload");
        assert_eq!(
            decode_media_header(&datagram),
            Err(WireError::TlvValueTruncated {
                offset: 0,
                tag: FEC_EXT_TAG,
                len: 10,
                remaining: 0,
            })
        );

        // A prefix shorter than a TLV header cannot name a tag at all.
        let header = MediaHeader {
            ext_len: 3,
            ..sample_header()
        };
        let datagram = packet(&header, &[0x00, 0x80, 0x00], b"payload");
        assert_eq!(
            decode_media_header(&datagram),
            Err(WireError::TlvHeaderTruncated {
                offset: 0,
                remaining: 3,
            })
        );

        // A well-formed list of two entries, one of them the FEC extension, is
        // accepted and the payload still starts after the area.
        let mut extensions = Vec::new();
        encode_fec_extension(
            &mut extensions,
            &FecParams {
                scheme_id: FEC_SCHEME_RS,
                data_packets: 3,
                repair_packets: 1,
                group: 2,
                group_count: 1,
                group_index: 0,
            },
        );
        put_tlv(&mut extensions, 0x8001, &[0xCC]);
        let header = MediaHeader {
            ext_len: extensions.len() as u16,
            ..sample_header()
        };
        let datagram = packet(&header, &extensions, b"payload");
        let (decoded, payload) = decode_media_header(&datagram).expect("a TLV list is accepted");
        assert_eq!(payload, b"payload");
        assert_eq!(decoded.ext_len as usize, extensions.len());
    }
}
