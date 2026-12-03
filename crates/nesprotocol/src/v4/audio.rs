//! The audio stream descriptor: one encoded mix, its layout, and opaque codec
//! configuration.
//!
//! # One mix, negotiated layouts
//!
//! A session has one logical audio mix, not one per window. The host encodes
//! that mix once per `(codec, layout, bitrate)` that at least one client needs,
//! and clients with the same layout share the stream. This descriptor is what
//! names such a stream: which codec, at what rate, in which speaker layout,
//! with how long a frame, and with what opaque codec configuration.
//!
//! The layout is negotiated, never assumed: a client reports the layout ids it
//! supports in `ClientProfile::audio_layouts`, a bitmask of layout ids, and the
//! host picks a stream for one of them. If the host cannot encode any of them,
//! the host says which layout it chose instead. Nothing here silently
//! downmixes, and nothing here guesses a channel count from a layout number it
//! does not know — an unknown layout id is refused so negotiation can choose
//! another from the client's mask.
//!
//! # Codec ids, not codec fields
//!
//! [`CODEC_OPUS`] is the first implementation, but `codec_id` is just a `u16`
//! and `config` is opaque bytes. Opus's mapping family and channel mapping
//! travel inside `config`; there is deliberately no `mapping_family` or
//! `channel_mapping` field here. A later codec is a new id with its own config,
//! and this descriptor does not change. The descriptor is also never allowed to
//! reinterpret a config: unknown bytes are carried through exactly.
//!
//! # Wire form
//!
//! The descriptor is a TLV body, so a field added later is a tag this build
//! skips rather than a layout that invalidates the message. The layout is one
//! value of
//!
//! ```text
//! [layout u16 LE] [channels u8] [speaker mask u64 LE, only for Custom]
//! ```
//!
//! The channel count travels with the layout rather than as a second field:
//! two places to say how many channels a stream has is two places to disagree,
//! and the count is only meaningful as a property of the layout. A known
//! layout's count is fixed (stereo 2, 5.1 6, 7.1 8) and is validated on encode
//! and decode; a custom layout's count must equal the bits set in its mask.
//! There is deliberately no `TAG_AUDIO_CHANNELS`: the layout value carries the
//! channel count, so there is one place to say it and one place to check it.
//!
//! These fields occupy `0x0200..=0x021F`, the audio descriptor block in the
//! wire's range table. A stream descriptor carries this body as one
//! length-delimited TLV, so the numbers are scoped to that value and do not
//! collide with the video (`0x0220..=0x023F`), report/clock
//! (`0x0240..=0x025F`) or general control (`0x0260..=0x7FFF`) blocks.
//!
//! `frame_duration_us` is the codec's packet duration, not a relation to the
//! video stream: audio is never synchronized to video, so no timestamp here
//! ties an audio frame to a picture.

use super::WireError;
use super::ids::StreamId;
use super::wire::{Tlv, find_tlv, put_tlv, read_tlvs};
use thiserror::Error;

/// Opus, the first audio codec implementation.
///
/// The id only. Everything Opus-specific — mapping family, channel mapping,
/// pre-skip — lives in [`AudioStreamDescriptor::config`] as opaque bytes, so
/// this descriptor stays codec-agnostic and a later codec is a new id.
pub const CODEC_OPUS: u16 = 1;

/// Stereo: front left and front right.
pub const LAYOUT_ID_STEREO: u16 = 1;

/// 5.1: front left/right/centre, LFE, back left/right.
pub const LAYOUT_ID_SURROUND_51: u16 = 2;

/// 7.1: 5.1 plus side left/right.
pub const LAYOUT_ID_SURROUND_71: u16 = 3;

/// The escape id for a layout whose speakers are described by a mask.
///
/// `u16::MAX` rather than the next free number: named layouts keep the low
/// ids, a mask is not another named layout, and the top of the range is where
/// an escape belongs. A custom layout's value carries an eight-byte speaker
/// mask after the layout id and channel count.
pub const LAYOUT_ID_CUSTOM: u16 = 0xFFFF;

/// The largest value a single TLV can hold.
const MAX_TLV_VALUE: usize = u16::MAX as usize;

/// The speaker layout of an audio stream.
///
/// `Custom` carries a 64-bit speaker mask, with one bit per speaker position.
/// Its channel count must match the number of bits set. The mask's bit
/// assignments are the codec mapping's business and stay opaque here; this
/// module only checks that the count and the mask agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChannelLayout {
    /// Two channels: front left, front right.
    Stereo,
    /// Six channels: front left/right/centre, LFE, back left/right.
    Surround51,
    /// Eight channels: 5.1 plus side left/right.
    Surround71,
    /// A speaker mask with one bit per channel.
    Custom(u64),
}

impl ChannelLayout {
    /// The wire id this layout travels as.
    pub fn id(&self) -> u16 {
        match self {
            Self::Stereo => LAYOUT_ID_STEREO,
            Self::Surround51 => LAYOUT_ID_SURROUND_51,
            Self::Surround71 => LAYOUT_ID_SURROUND_71,
            Self::Custom(_) => LAYOUT_ID_CUSTOM,
        }
    }

    /// How many channels this layout carries.
    ///
    /// For a custom layout this is the number of bits set in the mask, which
    /// is also the count the descriptor must declare.
    pub fn speaker_count(&self) -> u8 {
        match self {
            Self::Stereo => 2,
            Self::Surround51 => 6,
            Self::Surround71 => 8,
            Self::Custom(mask) => mask.count_ones() as u8,
        }
    }

    /// The layout's name, for refusals that must say which layout disagreed.
    fn name(&self) -> &'static str {
        match self {
            Self::Stereo => "stereo",
            Self::Surround51 => "5.1",
            Self::Surround71 => "7.1",
            Self::Custom(_) => "custom",
        }
    }
}

/// One encoded audio stream: a mix, a codec, a layout and opaque config.
///
/// `channels` and `layout` describe the same stream; they are validated
/// against each other rather than trusted, because a descriptor that says
/// "stereo" and "six channels" cannot be encoded honestly and must not be
/// guessed at by a receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStreamDescriptor {
    /// Which stream the audio packets name in their media header.
    pub stream_id: StreamId,
    /// The codec: [`CODEC_OPUS`] today, an id this build may not know later.
    pub codec_id: u16,
    /// Sample rate in Hz; 48000 for the first implementation.
    pub sample_rate: u32,
    /// Channel count. Must equal [`ChannelLayout::speaker_count`].
    pub channels: u8,
    /// The speaker layout the host encodes.
    pub layout: ChannelLayout,
    /// One codec frame's duration in microseconds.
    pub frame_duration_us: u32,
    /// Codec configuration, opaque to the wire and preserved byte for byte.
    pub config: Vec<u8>,
    /// FEC configuration, opaque to the wire.
    pub fec: Vec<u8>,
}

/// Tag for the stream id.
///
/// Audio descriptor fields occupy `0x0200..=0x021F`, the block the wire's range
/// table assigns to audio. The body is carried as one length-delimited TLV
/// inside a stream descriptor, so these numbers are read inside that value.
pub const TAG_AUDIO_STREAM: u16 = 0x0200;
/// Tag for the codec id.
pub const TAG_AUDIO_CODEC: u16 = 0x0201;
/// Tag for the sample rate.
pub const TAG_AUDIO_SAMPLE_RATE: u16 = 0x0202;
/// Tag for the layout value: `[layout u16][channels u8][mask u64?]`.
///
/// The third byte is the channel count; there is no `TAG_AUDIO_CHANNELS`
/// because the count is part of the layout, not a second statement of it.
pub const TAG_AUDIO_LAYOUT: u16 = 0x0203;
/// Tag for the codec frame duration.
pub const TAG_AUDIO_FRAME_DURATION: u16 = 0x0204;
/// Tag for the opaque codec configuration.
pub const TAG_AUDIO_CONFIG: u16 = 0x0205;
/// Tag for the opaque FEC configuration.
pub const TAG_AUDIO_FEC: u16 = 0x0206;

/// Why an audio descriptor could not be encoded or read.
///
/// Every variant names the field or count that was refused, as [`WireError`]
/// does, so a peer can tell a bad layout from a missing field.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum AudioError {
    /// Stream id 0 is not a stream.
    #[error("audio stream id 0 is not a stream")]
    ZeroStreamId,

    /// A stream cannot have no channels.
    #[error("audio stream declares 0 channels")]
    ZeroChannels,

    /// A required numeric field was zero.
    #[error("audio {field} is zero")]
    ZeroField { field: &'static str },

    /// The declared channel count disagrees with the layout.
    #[error(
        "audio layout {layout} has {expected} speaker(s) but {declared} channel(s) were declared"
    )]
    LayoutChannelMismatch {
        layout: &'static str,
        expected: u8,
        declared: u8,
    },

    /// A layout id this build does not implement.
    ///
    /// Refused rather than mapped to `Custom`: silently reinterpreting a
    /// layout id is exactly the downmix this wire forbids.
    #[error("audio layout id {id:#06x} is not one this build knows")]
    UnknownLayout { id: u16 },

    /// The layout value is the wrong width for the id it names.
    #[error("audio layout value is {len} bytes; this layout id needs exactly {expected}")]
    BadLayoutLength { len: usize, expected: usize },

    /// A required field did not arrive.
    #[error("audio descriptor is missing the {field} field")]
    MissingField { field: &'static str },

    /// A fixed-width field arrived with the wrong width.
    #[error("audio {field} is {len} bytes; expected {expected}")]
    BadFieldLength {
        field: &'static str,
        len: usize,
        expected: usize,
    },

    /// A field is longer than one TLV can carry.
    #[error("audio {field} is {len} bytes; a TLV value holds at most {max}")]
    FieldTooLong {
        field: &'static str,
        len: usize,
        max: usize,
    },

    /// The body is not a TLV list.
    #[error(transparent)]
    Wire(#[from] WireError),
}

/// Append one audio descriptor to `out` as a TLV list.
///
/// Non-negotiable fields — stream, codec, rate, layout, frame duration — are
/// always written. Empty `config` and `fec` are omitted, which decodes back to
/// empty; a present block is written verbatim, whatever it contains.
///
/// # Errors
///
/// [`AudioError::ZeroStreamId`], [`AudioError::ZeroChannels`],
/// [`AudioError::ZeroField`], [`AudioError::LayoutChannelMismatch`], and
/// [`AudioError::FieldTooLong`]. Every check runs before the first byte is
/// appended, so a refused descriptor leaves `out` untouched.
pub fn encode_audio_descriptor(
    out: &mut Vec<u8>,
    descriptor: &AudioStreamDescriptor,
) -> Result<(), AudioError> {
    validate(descriptor)?;

    // Written only after every check: a refusal must not leave a half body
    // that a caller could send by accident.
    put_tlv(out, TAG_AUDIO_STREAM, &descriptor.stream_id.to_le_bytes());
    put_tlv(out, TAG_AUDIO_CODEC, &descriptor.codec_id.to_le_bytes());
    put_tlv(
        out,
        TAG_AUDIO_SAMPLE_RATE,
        &descriptor.sample_rate.to_le_bytes(),
    );
    put_tlv(
        out,
        TAG_AUDIO_LAYOUT,
        &layout_value(&descriptor.layout, descriptor.channels),
    );
    put_tlv(
        out,
        TAG_AUDIO_FRAME_DURATION,
        &descriptor.frame_duration_us.to_le_bytes(),
    );
    if !descriptor.config.is_empty() {
        put_tlv(out, TAG_AUDIO_CONFIG, &descriptor.config);
    }
    if !descriptor.fec.is_empty() {
        put_tlv(out, TAG_AUDIO_FEC, &descriptor.fec);
    }
    Ok(())
}

/// Read one audio descriptor from a TLV body.
///
/// Unknown tags are skipped: the descriptor may be nested in a larger body, and
/// a field a newer peer added is not a reason to refuse the stream. Missing
/// required fields are refused rather than defaulted.
///
/// # Errors
///
/// [`AudioError::MissingField`], [`AudioError::BadFieldLength`],
/// [`AudioError::UnknownLayout`], [`AudioError::BadLayoutLength`],
/// [`AudioError::ZeroStreamId`], [`AudioError::ZeroChannels`],
/// [`AudioError::ZeroField`], [`AudioError::LayoutChannelMismatch`], and
/// [`AudioError::Wire`] for a body that is not a TLV list.
pub fn decode_audio_descriptor(body: &[u8]) -> Result<AudioStreamDescriptor, AudioError> {
    let tlvs = read_tlvs(body)?;

    let stream_id = u16_field(&tlvs, TAG_AUDIO_STREAM, "stream_id")?;
    if stream_id == 0 {
        return Err(AudioError::ZeroStreamId);
    }
    let codec_id = u16_field(&tlvs, TAG_AUDIO_CODEC, "codec_id")?;
    let sample_rate = u32_field(&tlvs, TAG_AUDIO_SAMPLE_RATE, "sample_rate")?;
    if sample_rate == 0 {
        return Err(AudioError::ZeroField {
            field: "sample_rate",
        });
    }

    let layout_bytes =
        find_tlv(&tlvs, TAG_AUDIO_LAYOUT).ok_or(AudioError::MissingField { field: "layout" })?;
    let (layout, channels) = decode_layout(layout_bytes)?;

    let frame_duration_us = u32_field(&tlvs, TAG_AUDIO_FRAME_DURATION, "frame_duration_us")?;
    if frame_duration_us == 0 {
        return Err(AudioError::ZeroField {
            field: "frame_duration_us",
        });
    }

    // Absent opaque blocks decode to empty, which is exactly what an empty
    // block encodes to. A present block is carried through untouched.
    let config = find_tlv(&tlvs, TAG_AUDIO_CONFIG).unwrap_or(&[]).to_vec();
    let fec = find_tlv(&tlvs, TAG_AUDIO_FEC).unwrap_or(&[]).to_vec();

    Ok(AudioStreamDescriptor {
        stream_id,
        codec_id,
        sample_rate,
        channels,
        layout,
        frame_duration_us,
        config,
        fec,
    })
}

/// Check everything that must hold before a descriptor is written.
fn validate(descriptor: &AudioStreamDescriptor) -> Result<(), AudioError> {
    if descriptor.stream_id == 0 {
        return Err(AudioError::ZeroStreamId);
    }
    if descriptor.sample_rate == 0 {
        return Err(AudioError::ZeroField {
            field: "sample_rate",
        });
    }
    if descriptor.frame_duration_us == 0 {
        return Err(AudioError::ZeroField {
            field: "frame_duration_us",
        });
    }
    check_channels(&descriptor.layout, descriptor.channels)?;
    for (field, len) in [
        ("config", descriptor.config.len()),
        ("fec", descriptor.fec.len()),
    ] {
        if len > MAX_TLV_VALUE {
            return Err(AudioError::FieldTooLong {
                field,
                len,
                max: MAX_TLV_VALUE,
            });
        }
    }
    Ok(())
}

/// The declared channel count must be the layout's own count.
///
/// Not clamped and not corrected: a mismatch is a descriptor that means two
/// different things, and picking either would be the silent downmix this wire
/// exists to prevent.
fn check_channels(layout: &ChannelLayout, channels: u8) -> Result<(), AudioError> {
    if channels == 0 {
        return Err(AudioError::ZeroChannels);
    }
    let expected = layout.speaker_count();
    if channels != expected {
        return Err(AudioError::LayoutChannelMismatch {
            layout: layout.name(),
            expected,
            declared: channels,
        });
    }
    Ok(())
}

/// `[layout u16 LE][channels u8]`, plus the mask for a custom layout.
fn layout_value(layout: &ChannelLayout, channels: u8) -> Vec<u8> {
    let mut value = Vec::with_capacity(11);
    value.extend_from_slice(&layout.id().to_le_bytes());
    value.push(channels);
    if let ChannelLayout::Custom(mask) = layout {
        value.extend_from_slice(&mask.to_le_bytes());
    }
    value
}

/// Read `[layout u16][channels u8][mask u64?]` and validate the count.
fn decode_layout(value: &[u8]) -> Result<(ChannelLayout, u8), AudioError> {
    if value.len() < 3 {
        // Too short for even an id and a count; three bytes is the floor.
        return Err(AudioError::BadLayoutLength {
            len: value.len(),
            expected: 3,
        });
    }
    let id = u16::from_le_bytes([value[0], value[1]]);
    let channels = value[2];

    let layout = match id {
        LAYOUT_ID_STEREO => ChannelLayout::Stereo,
        LAYOUT_ID_SURROUND_51 => ChannelLayout::Surround51,
        LAYOUT_ID_SURROUND_71 => ChannelLayout::Surround71,
        LAYOUT_ID_CUSTOM => {
            // Checked before indexing: the mask is the only part that is not a
            // fixed prefix of the value.
            if value.len() != 11 {
                return Err(AudioError::BadLayoutLength {
                    len: value.len(),
                    expected: 11,
                });
            }
            let mask = u64::from_le_bytes(value[3..].try_into().expect("checked to be 8 bytes"));
            ChannelLayout::Custom(mask)
        }
        // Refused before any length check: an id this build does not know has
        // no expected width, and guessing one would be reinterpreting it.
        _ => return Err(AudioError::UnknownLayout { id }),
    };
    // A named layout is exactly three bytes; eight extra bytes are a different
    // encoding, not padding this build may drop. The message names the one
    // width this id can have, not a choice.
    if id != LAYOUT_ID_CUSTOM && value.len() != 3 {
        return Err(AudioError::BadLayoutLength {
            len: value.len(),
            expected: 3,
        });
    }
    check_channels(&layout, channels)?;
    Ok((layout, channels))
}

/// The value of a required fixed-width field.
fn fixed<'a>(
    tlvs: &[Tlv<'a>],
    tag: u16,
    field: &'static str,
    expected: usize,
) -> Result<&'a [u8], AudioError> {
    let value = find_tlv(tlvs, tag).ok_or(AudioError::MissingField { field })?;
    if value.len() != expected {
        return Err(AudioError::BadFieldLength {
            field,
            len: value.len(),
            expected,
        });
    }
    Ok(value)
}

/// A required two-byte little-endian field.
fn u16_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u16, AudioError> {
    let value = fixed(tlvs, tag, field, 2)?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

/// A required four-byte little-endian field.
fn u32_field(tlvs: &[Tlv<'_>], tag: u16, field: &'static str) -> Result<u32, AudioError> {
    let value = fixed(tlvs, tag, field, 4)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(layout: ChannelLayout, channels: u8) -> AudioStreamDescriptor {
        AudioStreamDescriptor {
            stream_id: 7,
            codec_id: CODEC_OPUS,
            sample_rate: 48_000,
            channels,
            layout,
            frame_duration_us: 20_000,
            config: vec![0x01, 0x00, 0x02],
            fec: vec![0x01, 0x0A],
        }
    }

    fn named_layout_bytes(id: u16, channels: u8) -> Vec<u8> {
        let [lo, hi] = id.to_le_bytes();
        vec![lo, hi, channels]
    }

    /// `[id u16][channels u8][mask u64]` for a custom layout.
    fn custom_layout_bytes(channels: u8, mask: u64) -> Vec<u8> {
        let mut value = named_layout_bytes(LAYOUT_ID_CUSTOM, channels);
        value.extend_from_slice(&mask.to_le_bytes());
        value
    }

    fn encoded(descriptor: &AudioStreamDescriptor) -> Vec<u8> {
        let mut body = Vec::new();
        encode_audio_descriptor(&mut body, descriptor).expect("descriptor encodes");
        body
    }

    fn body_with(
        stream: u16,
        codec: u16,
        sample_rate: u32,
        layout: &[u8],
        frame_duration_us: u32,
    ) -> Vec<u8> {
        let mut body = Vec::new();
        put_tlv(&mut body, TAG_AUDIO_STREAM, &stream.to_le_bytes());
        put_tlv(&mut body, TAG_AUDIO_CODEC, &codec.to_le_bytes());
        put_tlv(&mut body, TAG_AUDIO_SAMPLE_RATE, &sample_rate.to_le_bytes());
        put_tlv(&mut body, TAG_AUDIO_LAYOUT, layout);
        put_tlv(
            &mut body,
            TAG_AUDIO_FRAME_DURATION,
            &frame_duration_us.to_le_bytes(),
        );
        body
    }

    #[test]
    fn stereo_five_one_and_seven_one_layouts_round_trip() {
        for (layout, channels) in [
            (ChannelLayout::Stereo, 2u8),
            (ChannelLayout::Surround51, 6),
            (ChannelLayout::Surround71, 8),
        ] {
            let descriptor = sample(layout, channels);
            let body = encoded(&descriptor);

            let tlvs = read_tlvs(&body).expect("body is a TLV list");
            let value = find_tlv(&tlvs, TAG_AUDIO_LAYOUT).expect("layout is present");
            assert_eq!(
                value,
                named_layout_bytes(layout.id(), channels),
                "the layout is [layout u16][channels u8], not a second encoding"
            );

            let decoded = decode_audio_descriptor(&body).expect("descriptor decodes");
            assert_eq!(decoded, descriptor);
        }
    }

    #[test]
    fn an_unknown_codec_config_is_preserved_byte_for_byte() {
        let config = vec![0xDE, 0xAD, 0x00, 0xFF, 0x00, 0x02, 0x00, 0x01, 0x42];
        let fec = vec![0xAA, 0x55, 0xFF, 0x00];
        let mut descriptor = sample(ChannelLayout::Stereo, 2);
        descriptor.codec_id = 0x4242;
        descriptor.config = config.clone();
        descriptor.fec = fec.clone();

        let decoded = decode_audio_descriptor(&encoded(&descriptor)).expect("descriptor decodes");

        assert_eq!(decoded.codec_id, 0x4242);
        assert_eq!(
            decoded.config, config,
            "opaque config must not be reinterpreted"
        );
        assert_eq!(
            decoded.fec, fec,
            "opaque FEC config must not be reinterpreted"
        );
    }

    #[test]
    fn a_layout_with_the_wrong_channel_count_is_refused() {
        let descriptor = sample(ChannelLayout::Surround51, 2);
        let mut body = Vec::new();
        let err = encode_audio_descriptor(&mut body, &descriptor).expect_err("must refuse");
        assert!(matches!(err, AudioError::LayoutChannelMismatch { .. }));
        assert!(
            body.is_empty(),
            "a refused descriptor must not leave bytes behind"
        );

        let forged = body_with(
            7,
            CODEC_OPUS,
            48_000,
            &named_layout_bytes(LAYOUT_ID_SURROUND_51, 2),
            20_000,
        );
        let err = decode_audio_descriptor(&forged).expect_err("must refuse");
        assert!(matches!(err, AudioError::LayoutChannelMismatch { .. }));
    }

    #[test]
    fn a_custom_layout_round_trips_with_its_speaker_mask() {
        let mask = 0b1011u64;
        let descriptor = sample(ChannelLayout::Custom(mask), 3);

        let body = encoded(&descriptor);
        let tlvs = read_tlvs(&body).expect("body is a TLV list");
        assert_eq!(find_tlv(&tlvs, TAG_AUDIO_LAYOUT).expect("layout").len(), 11);

        let decoded = decode_audio_descriptor(&body).expect("descriptor decodes");
        assert_eq!(decoded.layout, ChannelLayout::Custom(mask));
        assert_eq!(decoded.channels, 3);
    }

    #[test]
    fn a_zero_stream_id_is_refused() {
        let mut descriptor = sample(ChannelLayout::Stereo, 2);
        descriptor.stream_id = 0;

        let mut body = Vec::new();
        let err = encode_audio_descriptor(&mut body, &descriptor).expect_err("must refuse");
        assert!(matches!(err, AudioError::ZeroStreamId));
    }

    #[test]
    fn an_unknown_layout_id_is_refused_rather_than_guessed() {
        let forged = body_with(7, CODEC_OPUS, 48_000, &named_layout_bytes(4, 2), 20_000);
        let err = decode_audio_descriptor(&forged).expect_err("must refuse");
        assert!(matches!(err, AudioError::UnknownLayout { id: 4 }));
    }

    #[test]
    fn a_custom_mask_with_the_wrong_channel_count_is_refused() {
        // Three bits set, four channels declared.
        let mask = 0b1011u64;
        let descriptor = sample(ChannelLayout::Custom(mask), 4);

        let mut body = Vec::new();
        let err = encode_audio_descriptor(&mut body, &descriptor).expect_err("must refuse");
        assert!(matches!(
            err,
            AudioError::LayoutChannelMismatch {
                expected: 3,
                declared: 4,
                ..
            }
        ));
        assert!(body.is_empty());

        let forged = body_with(7, CODEC_OPUS, 48_000, &custom_layout_bytes(4, mask), 20_000);
        let err = decode_audio_descriptor(&forged).expect_err("must refuse");
        assert!(matches!(
            err,
            AudioError::LayoutChannelMismatch {
                expected: 3,
                declared: 4,
                ..
            }
        ));
    }

    #[test]
    fn empty_config_and_fec_round_trip_as_empty() {
        let mut descriptor = sample(ChannelLayout::Stereo, 2);
        descriptor.config.clear();
        descriptor.fec.clear();

        let body = encoded(&descriptor);
        let tlvs = read_tlvs(&body).expect("body is a TLV list");
        assert!(
            find_tlv(&tlvs, TAG_AUDIO_CONFIG).is_none(),
            "an empty config must not become a zero-length TLV"
        );
        assert!(
            find_tlv(&tlvs, TAG_AUDIO_FEC).is_none(),
            "an empty FEC block must not become a zero-length TLV"
        );

        let decoded = decode_audio_descriptor(&body).expect("descriptor decodes");
        assert_eq!(decoded, descriptor);
        assert!(decoded.config.is_empty());
        assert!(decoded.fec.is_empty());
    }

    #[test]
    fn an_unknown_tag_in_the_body_is_ignored() {
        let mut forged = body_with(
            7,
            CODEC_OPUS,
            48_000,
            &named_layout_bytes(LAYOUT_ID_STEREO, 2),
            20_000,
        );
        put_tlv(&mut forged, 0x7FFF, &[0xDE, 0xAD, 0xBE, 0xEF]);

        let decoded = decode_audio_descriptor(&forged).expect("unknown tags are skipped");
        assert_eq!(decoded.stream_id, 7);
        assert_eq!(decoded.layout, ChannelLayout::Stereo);
        assert_eq!(decoded.channels, 2);
        assert!(decoded.config.is_empty());
        assert!(decoded.fec.is_empty());
    }

    #[test]
    fn an_oversized_config_is_refused() {
        let mut descriptor = sample(ChannelLayout::Stereo, 2);
        descriptor.config = vec![0u8; MAX_TLV_VALUE + 1];

        let mut body = Vec::new();
        let err = encode_audio_descriptor(&mut body, &descriptor).expect_err("must refuse");
        assert!(matches!(
            err,
            AudioError::FieldTooLong {
                field: "config",
                max: MAX_TLV_VALUE,
                ..
            }
        ));
        assert!(body.is_empty());
    }

    #[test]
    fn a_zero_sample_rate_is_refused() {
        let mut descriptor = sample(ChannelLayout::Stereo, 2);
        descriptor.sample_rate = 0;

        let mut body = Vec::new();
        let err = encode_audio_descriptor(&mut body, &descriptor).expect_err("must refuse");
        assert!(matches!(
            err,
            AudioError::ZeroField {
                field: "sample_rate"
            }
        ));
        assert!(body.is_empty());

        let forged = body_with(
            7,
            CODEC_OPUS,
            0,
            &named_layout_bytes(LAYOUT_ID_STEREO, 2),
            20_000,
        );
        let err = decode_audio_descriptor(&forged).expect_err("must refuse");
        assert!(matches!(
            err,
            AudioError::ZeroField {
                field: "sample_rate"
            }
        ));
    }

    #[test]
    fn a_zero_frame_duration_is_refused() {
        let mut descriptor = sample(ChannelLayout::Stereo, 2);
        descriptor.frame_duration_us = 0;

        let mut body = Vec::new();
        let err = encode_audio_descriptor(&mut body, &descriptor).expect_err("must refuse");
        assert!(matches!(
            err,
            AudioError::ZeroField {
                field: "frame_duration_us"
            }
        ));
        assert!(body.is_empty());

        let forged = body_with(
            7,
            CODEC_OPUS,
            48_000,
            &named_layout_bytes(LAYOUT_ID_STEREO, 2),
            0,
        );
        let err = decode_audio_descriptor(&forged).expect_err("must refuse");
        assert!(matches!(
            err,
            AudioError::ZeroField {
                field: "frame_duration_us"
            }
        ));
    }
}
