//! # nesmedia — what a client knows about a stream without decoding it
//!
//! The types the transport ([`nesclient`]) and the decoder (`nesrecon`) both
//! speak: which codec a unit is in, what colour the stream says it carries,
//! how a PyroWave frame rides the decode channel, and where the host's cursor
//! is. They live here rather than in either of those so that a client with
//! its own decoder -- the mobile app, on the platform's hardware decoder --
//! can take the transport without taking Vulkan with it.
//!
//! Nothing in here touches a GPU, a socket or a sound card.
//!
//! [`nesclient`]: ../nesclient/index.html

pub mod bitstream;
pub mod cursor;
pub mod pyro_unit;

pub use bitstream::{StreamColour, colour_of, pyrowave_stream};
pub use cursor::{CursorImage, CursorState};

/// A unit's codec, as the decode channel carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
    H265,
    AV1,
    /// The LAN codec. Its units are collected PyroWave frames in the layout
    /// [`pyro_unit::encode`] writes, not coded access units.
    PyroWave,
}

impl VideoCodec {
    /// The codec a `nesprotocol` codec byte names, if it names one.
    pub fn from_protocol_id(id: u8) -> Option<Self> {
        match id {
            nesprotocol::CODEC_H264 => Some(Self::H264),
            nesprotocol::CODEC_H265 => Some(Self::H265),
            nesprotocol::CODEC_AV1 => Some(Self::AV1),
            nesprotocol::CODEC_PYROWAVE => Some(Self::PyroWave),
            _ => None,
        }
    }

    pub fn to_protocol_id(self) -> u8 {
        match self {
            Self::H264 => nesprotocol::CODEC_H264,
            Self::H265 => nesprotocol::CODEC_H265,
            Self::AV1 => nesprotocol::CODEC_AV1,
            Self::PyroWave => nesprotocol::CODEC_PYROWAVE,
        }
    }
}

/// Which of the two colour spaces this client presents.
///
/// There is deliberately no BT.601 variant: nothing this client is pointed at
/// encodes it, and every colour bug this path has had came from a knob that
/// could be set to the wrong thing.
///
/// Range is *not* part of this choice - see [`ColourRange`]. It used to be, on
/// the reasoning that our hosts always encode full range, and that stopped
/// being true: `VK_VALVE_video_encode_rgb_conversion` on VCN 5 converts to
/// limited range whatever it is asked for, so a host that wants the hardware
/// matrix has to send limited range and say so. Foreign streams - a file, the
/// comparison corpus - were never covered by that reasoning to begin with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColourSpace {
    /// Full-range BT.709. SDR, and what every host sends today.
    #[default]
    Sdr709,
    /// Full-range BT.2100 PQ, whose matrix is BT.2020 non-constant-luminance.
    ///
    /// This selects the matrix and nothing else. The PQ transfer function stays
    /// in the signal; presenting it correctly is the swapchain colour space's
    /// job, not the conversion shader's.
    Hdr2100Pq,
}

/// How the stream quantised its samples.
///
/// The stream says which it used - `video_full_range_flag` in H.264 and H.265,
/// `color_range` in AV1 - so this is read from the bitstream rather than
/// assumed. Getting it wrong is not subtle: limited samples read as full come
/// out washed out, with black sitting at about six percent grey, and full
/// samples read as limited come out crushed and over-saturated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColourRange {
    /// The whole range of the sample. What our own encoder asks for.
    #[default]
    Full,
    /// The studio range: luma 16..235 and chroma 16..240, scaled to the bit
    /// depth. What VCN 5 produces regardless of what it was asked for.
    Limited,
}

#[cfg(test)]
mod tests {
    use super::VideoCodec;

    #[test]
    fn every_codec_survives_the_protocol_byte() {
        for codec in [
            VideoCodec::H264,
            VideoCodec::H265,
            VideoCodec::AV1,
            VideoCodec::PyroWave,
        ] {
            assert_eq!(
                VideoCodec::from_protocol_id(codec.to_protocol_id()),
                Some(codec)
            );
        }
        assert_eq!(VideoCodec::from_protocol_id(u8::MAX), None);
    }
}
