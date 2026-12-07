//! What `neswire`'s audio stream actually is, sent once ahead of the packets.
//!
//! # Why this exists
//!
//! The Opus frames on the audio IPC socket say nothing about themselves. The
//! hub knows that a datagram is Opus because its codec byte says so, but not the
//! sample rate, the layout, the frame duration, the bitrate or the loss budget
//! the encoder was given -- so it had to be told the same values a second time,
//! on a second command line, and the two could disagree without anyone
//! noticing. A client handed a descriptor that said 20 ms while the encoder was
//! producing 10 ms frames decodes every packet into half a frame and never
//! reports an error.
//!
//! So the encoder describes its stream on the socket, once, before the first
//! packet. The hub reads it and forwards it; no operator types it twice.
//!
//! # Why a control datagram and not a frame
//!
//! The existing `STREAM_AUDIO` frame format is unchanged, and a receiver that
//! predates this treats the datagram as malformed and skips it -- one warning
//! at startup, not a stream of them. Carrying the config inside the frame
//! format instead would have changed every packet's header to describe
//! something that is constant for the session.
//!
//! # Why fixed little-endian
//!
//! Same reason as the rest of this crate: both ends are the same architecture
//! today, and a wire format that depends on that is a bug waiting for one
//! side to be built elsewhere. Every multi-byte field is little-endian and
//! every field is at a fixed offset, so a reader neither guesses nor scans.

/// Seven bytes, not four: the audio socket is told apart from a video frame by
/// more than a single wrong-byte chance, and `NESWAC1` also carries the version
/// in its last byte the way the rest of this crate's magics do not.
pub const AUDIO_CONFIG_MAGIC: [u8; 7] = *b"NESWAC1";

/// The only version this crate writes or reads.
pub const AUDIO_CONFIG_VERSION: u8 = 1;

/// Fixed size of an encoded config: magic, version, and the fields below.
///
/// `7 magic + 1 version + 4 rate + 1 channels + 1 layout + 4 duration +
/// 4 bitrate + 1 loss`.
pub const AUDIO_CONFIG_LEN: usize = 23;

/// Interleaved left/right. The only layout this version can describe.
pub const LAYOUT_STEREO: u8 = 0;

/// Channels in a stereo stream. Named rather than written as `2` everywhere,
/// because "two" means the layout here and a channel count elsewhere.
pub const STEREO_CHANNELS: u8 = 2;

/// The stream `neswire` produces by default and the one v4 clients expect.
///
/// Written out rather than left to a caller to remember: the whole point of
/// sending it is that there is one place these numbers are stated.
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u8 = STEREO_CHANNELS;
pub const FRAME_DURATION_US: u32 = 10_000;
/// Samples per channel in one default frame.
///
/// The decoder needs the exact missing duration for FEC and PLC; deriving it
/// from the same two numbers that describe the stream keeps the 10 ms contract
/// from being restated as a literal.
pub const FRAME_SAMPLES: usize = (SAMPLE_RATE as usize * FRAME_DURATION_US as usize) / 1_000_000;
pub const BITRATE_KBPS: u32 = 128;
pub const FEC_EXPECTED_LOSS: u8 = 10;

/// The packet durations Opus can code, in microseconds: 2.5 ms to 120 ms.
///
/// Outside this range libopus refuses the frame, so a config that names one is
/// describing a stream no Opus encoder can produce. The lower bound is the
/// 2.5 ms frame, not a round number.
pub const MIN_FRAME_DURATION_US: u32 = 2_500;
pub const MAX_FRAME_DURATION_US: u32 = 120_000;

/// The description of one audio stream, as the encoder emits it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioConfig {
    /// Samples per second per channel. 48 kHz for Opus at its native rate.
    pub sample_rate: u32,
    /// Channels in the encoded stream. Two for the only layout here.
    pub channels: u8,
    /// One of the `LAYOUT_*` constants. Stereo only in this version.
    pub layout: u8,
    /// Length of one Opus packet in microseconds, e.g. 10_000 for 10 ms.
    pub frame_duration_us: u32,
    /// Total bitrate for all channels, in kilobits per second.
    ///
    /// Total rather than per-channel: what a client budgets for is the stream,
    /// and a per-channel figure means a different total for every layout.
    pub bitrate_kbps: u32,
    /// The packet loss the encoder was told to expect, as a percentage.
    ///
    /// In-band FEC is only worth its bytes if the far end knows how much
    /// redundancy it is paying for, and only the sender chose that number.
    pub fec_expected_loss: u8,
}

impl Default for AudioConfig {
    /// The v4 stream: 48 kHz stereo, 10 ms frames, 128 kbps, 10% expected loss.
    fn default() -> Self {
        Self {
            sample_rate: SAMPLE_RATE,
            channels: CHANNELS,
            layout: LAYOUT_STEREO,
            frame_duration_us: FRAME_DURATION_US,
            bitrate_kbps: BITRATE_KBPS,
            fec_expected_loss: FEC_EXPECTED_LOSS,
        }
    }
}

impl AudioConfig {
    /// Encode as one datagram's payload.
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(AUDIO_CONFIG_LEN);
        buf.extend_from_slice(&AUDIO_CONFIG_MAGIC);
        buf.push(AUDIO_CONFIG_VERSION);
        buf.extend_from_slice(&self.sample_rate.to_le_bytes());
        buf.push(self.channels);
        buf.push(self.layout);
        buf.extend_from_slice(&self.frame_duration_us.to_le_bytes());
        buf.extend_from_slice(&self.bitrate_kbps.to_le_bytes());
        buf.push(self.fec_expected_loss);
        buf
    }

    /// Decode one. `None` when the bytes are not a config this version can act
    /// on, which is every malformed case: too short, another magic, another
    /// version, or a value that names no stream.
    ///
    /// A payload *longer* than [`AUDIO_CONFIG_LEN`] is read and its tail
    /// ignored, so a newer encoder appending a field still describes its stream
    /// to a hub that predates it.
    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < AUDIO_CONFIG_LEN {
            return None;
        }
        if buf[..AUDIO_CONFIG_MAGIC.len()] != AUDIO_CONFIG_MAGIC {
            return None;
        }
        if buf[7] != AUDIO_CONFIG_VERSION {
            return None;
        }

        let sample_rate = u32::from_le_bytes(buf[8..12].try_into().ok()?);
        let channels = buf[12];
        let layout = buf[13];
        let frame_duration_us = u32::from_le_bytes(buf[14..18].try_into().ok()?);
        let bitrate_kbps = u32::from_le_bytes(buf[18..22].try_into().ok()?);
        let fec_expected_loss = buf[22];

        // Each of these names no stream rather than a slightly wrong one. A
        // zero rate divides every conversion downstream by zero; a zero channel
        // count has no interleaving; a layout this version does not implement
        // would be read as stereo and played wrong, which is worse than no
        // audio at all. A duration outside Opus's 2.5-120 ms range describes a
        // frame libopus will refuse to encode.
        if sample_rate == 0
            || channels == 0
            || layout != LAYOUT_STEREO
            || !(MIN_FRAME_DURATION_US..=MAX_FRAME_DURATION_US).contains(&frame_duration_us)
        {
            return None;
        }
        // Stereo means two channels, and a config claiming otherwise is one
        // that the encoder and this decoder disagree about; a hub that
        // forwarded it would announce a layout the frames do not have.
        if channels != STEREO_CHANNELS {
            return None;
        }

        Some(Self {
            sample_rate,
            channels,
            layout,
            frame_duration_us,
            bitrate_kbps,
            fec_expected_loss,
        })
    }

    /// Samples per channel in one packet, from the rate and the duration.
    ///
    /// The hub and the client both need this to size a decode buffer, and both
    /// would otherwise compute it and could round differently.
    pub fn frame_size(&self) -> u32 {
        (u64::from(self.sample_rate) * u64::from(self.frame_duration_us) / 1_000_000) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> AudioConfig {
        AudioConfig {
            sample_rate: 48_000,
            channels: 2,
            layout: LAYOUT_STEREO,
            frame_duration_us: 10_000,
            bitrate_kbps: 128,
            fec_expected_loss: 10,
        }
    }

    #[test]
    fn a_config_survives_the_wire() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&config().encode());
        assert_eq!(buf.len(), AUDIO_CONFIG_LEN);
        assert_eq!(AudioConfig::decode(&buf), Some(config()));
    }

    #[test]
    fn the_defaults_are_the_v4_stream() {
        // 10 ms stereo at 128 kbps total with a 10% loss budget. A change here
        // changes what every v4 client is told, so it is stated once.
        let d = AudioConfig::default();
        assert_eq!(d, config());
        assert_eq!(d.frame_size(), 480);
        assert_eq!(d.bitrate_kbps, d.channels as u32 * 64);
    }

    #[test]
    fn the_wire_is_fixed_little_endian() {
        // Byte for byte, because a reader finds every field by offset and a
        // field written in the wrong order is not a smaller error.
        let bytes = config().encode();
        assert_eq!(&bytes[..7], b"NESWAC1");
        assert_eq!(bytes[7], 1);
        assert_eq!(&bytes[8..12], &48_000u32.to_le_bytes());
        assert_eq!(bytes[12], 2);
        assert_eq!(bytes[13], LAYOUT_STEREO);
        assert_eq!(&bytes[14..18], &10_000u32.to_le_bytes());
        assert_eq!(&bytes[18..22], &128u32.to_le_bytes());
        assert_eq!(bytes[22], 10);
    }

    #[test]
    fn another_magic_or_version_is_not_read() {
        let good = config().encode();

        let mut wrong_magic = good.clone();
        wrong_magic[0] = b'X';
        assert_eq!(AudioConfig::decode(&wrong_magic), None);

        // The existing video/audio frame magic must not pass for this.
        let mut foreign = good.clone();
        foreign[..4].copy_from_slice(b"NSTR");
        assert_eq!(AudioConfig::decode(&foreign), None);

        let mut wrong_version = good.clone();
        wrong_version[7] = 2;
        assert_eq!(AudioConfig::decode(&wrong_version), None);
    }

    #[test]
    fn a_truncated_config_is_refused_rather_than_guessed() {
        let bytes = config().encode();
        for n in 0..AUDIO_CONFIG_LEN {
            assert_eq!(AudioConfig::decode(&bytes[..n]), None, "{n} bytes");
        }
    }

    #[test]
    fn a_longer_config_is_read_and_its_tail_ignored() {
        // So a newer encoder that appends a field still describes its stream
        // to a hub that predates it.
        let mut bytes = config().encode();
        bytes.extend_from_slice(&[0xAA; 5]);
        assert_eq!(AudioConfig::decode(&bytes), Some(config()));
    }

    #[test]
    fn values_that_name_no_stream_are_refused() {
        // Zero rate: every conversion downstream divides by it.
        let mut zero_rate = config();
        zero_rate.sample_rate = 0;
        assert_eq!(AudioConfig::decode(&zero_rate.encode()), None);

        // Zero channels: there is nothing to interleave.
        let mut zero_channels = config();
        zero_channels.channels = 0;
        assert_eq!(AudioConfig::decode(&zero_channels.encode()), None);

        // A layout this version cannot play, read as stereo, would be played
        // wrong rather than not at all.
        let mut surround = config();
        surround.layout = 1;
        assert_eq!(AudioConfig::decode(&surround.encode()), None);

        // Stereo with a channel count that is not two: the encoder and this
        // reader disagree, and a hub forwarding it would announce a layout the
        // frames do not have.
        let mut six = config();
        six.channels = 6;
        assert_eq!(AudioConfig::decode(&six.encode()), None);
    }

    /// Opus codes short frames (2.5 ms) and long ones (120 ms), and nothing
    /// outside that: a config naming such a frame describes a stream the codec
    /// will not produce.
    #[test]
    fn a_frame_duration_opus_cannot_code_is_refused() {
        for duration in [MIN_FRAME_DURATION_US, MAX_FRAME_DURATION_US] {
            let ok = AudioConfig {
                frame_duration_us: duration,
                ..config()
            };
            assert_eq!(AudioConfig::decode(&ok.encode()), Some(ok));
        }

        for duration in [0, MIN_FRAME_DURATION_US - 1, MAX_FRAME_DURATION_US + 1] {
            let bad = AudioConfig {
                frame_duration_us: duration,
                ..config()
            };
            assert_eq!(
                AudioConfig::decode(&bad.encode()),
                None,
                "{duration} us was described as a frame Opus can code"
            );
        }
    }

    /// The frame size the hub and client size buffers with follows from the
    /// numbers on the wire, including one that is not the default.
    #[test]
    fn frame_size_follows_the_rate_and_duration() {
        assert_eq!(config().frame_size(), 480);
        assert_eq!(
            AudioConfig {
                frame_duration_us: 20_000,
                ..config()
            }
            .frame_size(),
            960
        );
        assert_eq!(
            AudioConfig {
                sample_rate: 24_000,
                ..config()
            }
            .frame_size(),
            240
        );
    }
}
