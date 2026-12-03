//! Parsing the layer's IPC datagrams into v4 captures.
//!
//! Plan 2A keeps `nescapture` and its existing Unix IPC as the capture
//! boundary: the layer encodes, `neshub` carries the bytes. This module is the
//! seam where one IPC datagram becomes one [`EncodedCapture`] the v4 host can
//! hand to its pre-encoded encoder adapter.
//!
//! The IPC has no window identity: a layer captures one Vulkan surface and does
//! not know the compositor's catalog. Plan 2A therefore reports every frame as
//! the synthetic window [`SYNTHETIC_WINDOW`] (`1`) and says so in the catalog;
//! it is not a real compositor window id. Plan 2B2's catalog host reads the
//! sender's pid instead and reports window `0` here, meaning "the host's
//! pid-to-window map decides", via [`parse_capture_for`].

// The v4 host that consumes these lands in the next task; until it does, a
// non-test build has no caller for them. The unit tests below do call every
// item, so this is not a place to hide untested code.
#![cfg_attr(not(test), allow(dead_code))]

use nesprotocol::v4::WindowId;
use nesprotocol::v4::codec::codec_id_from_ipc;
use nesprotocol::{DecodedIpcFrame, FLAG_KEYFRAME, IPC_HEADER_LEN, STREAM_VIDEO, decode_ipc_frame};

/// The window id Plan 2A reports for the one layer-captured surface.
///
/// Synthetic: the layer IPC carries no window identity, so the 2A host
/// advertises this id in its catalog and every frame from the layer is
/// attributed to it. A real `WindowId` from the compositor is Plan 2B's job;
/// the catalog host never sees this id, because its layer frames are
/// attributed by sender pid instead.
pub const SYNTHETIC_WINDOW: WindowId = 1;

/// The window a pid-attributed capture names before the host maps it.
///
/// `WindowId` 0 names no window. [`parse_capture_for`] uses it for a frame
/// whose window is the host's pid-to-window map to decide, so a reader cannot
/// mistake it for the 2A synthetic window or for a compositor id.
pub const UNMAPPED_WINDOW: WindowId = 0;

/// One encoded video frame from the layer, in v4 terms.
///
/// `data` is the codec's own bytes, exactly as the IPC carried them. Nothing
/// here re-frames or copies through another representation: the v4 host splits
/// these bytes into media datagrams downstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedCapture {
    /// Which window the frame belongs to.
    ///
    /// [`SYNTHETIC_WINDOW`] on the 2A path, and [`UNMAPPED_WINDOW`] on the
    /// pid-attributed path, where the host replaces it with the window its
    /// `LayerStream` map names.
    pub window: WindowId,
    /// The frame's sequence number, taken from the IPC timestamp.
    ///
    /// The IPC has no separate sequence, so the encoder's millisecond
    /// timestamp doubles as one: within a session it is monotonic, which is all
    /// ordering needs.
    pub seq: u32,
    /// When the encoder produced the frame, in microseconds.
    ///
    /// This is the encoder's monotonic clock (`timestamp_ms * 1000`), not a
    /// wall-clock epoch time. It is meaningful when compared with other
    /// `sent_us` values from the same encoder, not against another host's
    /// clock.
    pub sent_us: u64,
    /// The v4 codec id, not the IPC codec byte. See [`nesprotocol::v4::codec`].
    pub codec_id: u16,
    pub width: u32,
    pub height: u32,
    /// True only when the IPC frame carried [`FLAG_KEYFRAME`].
    ///
    /// [`nesprotocol::FLAG_RECONFIG`] is deliberately not part of this: a
    /// reconfiguration is a new codec or depth, not a picture a decoder can
    /// start from. The decoder-facing keyframe request path relies on that
    /// distinction.
    pub keyframe: bool,
    /// The encoded payload, byte for byte.
    pub data: Vec<u8>,
}

/// Parse one IPC datagram from the layer into a v4 capture.
///
/// Returns `None` for anything that is not a well-formed video frame with a
/// codec this build knows: a short buffer, a foreign magic, an audio or
/// PyroWave-*message* stream, a payload length that is not exactly the
/// datagram's remainder, an empty payload, zero width or height, or an unknown
/// codec. A malformed frame is dropped, never guessed at.
///
/// The capture is the 2A synthetic window. [`parse_capture_for`] is the same
/// parse with the window the caller will attribute it to.
pub fn parse_capture(datagram: &[u8]) -> Option<EncodedCapture> {
    parse_capture_for(datagram, SYNTHETIC_WINDOW)
}

/// [`parse_capture`], naming the window the caller attributes the frame to.
///
/// The pid-attributed path passes [`UNMAPPED_WINDOW`]: the pid comes from the
/// socket's credentials and only the host's `LayerStream` map knows which
/// window that pid supplies.
pub fn parse_capture_for(datagram: &[u8], window: WindowId) -> Option<EncodedCapture> {
    let frame = decode_ipc_frame(datagram)?;

    // `decode_ipc_frame` accepts a datagram longer than the payload it
    // declares, so two frames spliced into one datagram or one frame with a
    // stray byte would read as valid. The IPC sends exactly one frame per
    // datagram: anything after the payload is a sender bug, not padding.
    if datagram.len() != IPC_HEADER_LEN + frame.data.len() {
        return None;
    }

    capture_from_ipc(frame, window)
}

fn capture_from_ipc(frame: DecodedIpcFrame<'_>, window: WindowId) -> Option<EncodedCapture> {
    if frame.stream_type != STREAM_VIDEO {
        return None;
    }
    // A frame with no encoded bytes and a frame that names no pixels are both
    // headers a receiver cannot use; accepting them would advertise a picture
    // that does not exist.
    if frame.data.is_empty() || frame.width == 0 || frame.height == 0 {
        return None;
    }
    let codec_id = codec_id_from_ipc(frame.codec)?;
    Some(EncodedCapture {
        window,
        seq: frame.timestamp_ms,
        sent_us: u64::from(frame.timestamp_ms) * 1000,
        codec_id,
        width: u32::from(frame.width),
        height: u32::from(frame.height),
        keyframe: frame.flags & FLAG_KEYFRAME != 0,
        data: frame.data.to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::codec::{CODEC_ID_AV1, CODEC_ID_H264, CODEC_ID_PYROWAVE};
    use nesprotocol::{
        CODEC_AV1, CODEC_H264, CODEC_PYROWAVE, FLAG_KEYFRAME, FLAG_RECONFIG, STREAM_AUDIO,
        STREAM_VIDEO, encode_ipc_frame,
    };

    const PAYLOAD: &[u8] = b"one encoded slice, byte for byte";

    fn ipc(stream: u8, codec: u8, flags: u8, timestamp_ms: u32, data: &[u8]) -> Vec<u8> {
        encode_ipc_frame(stream, codec, flags, timestamp_ms, 1920, 1080, data)
    }

    fn video(codec: u8, flags: u8, timestamp_ms: u32, data: &[u8]) -> Vec<u8> {
        ipc(STREAM_VIDEO, codec, flags, timestamp_ms, data)
    }

    #[test]
    fn an_ipc_video_frame_becomes_an_encoded_capture() {
        let datagram = video(CODEC_H264, FLAG_KEYFRAME, 1234, PAYLOAD);

        let capture = parse_capture(&datagram).expect("a video IPC datagram parses");

        assert_eq!(capture.window, 1);
        assert_eq!(capture.seq, 1234);
        assert_eq!(capture.sent_us, 1_234_000);
        assert_eq!(capture.codec_id, CODEC_ID_H264);
        assert_eq!(capture.width, 1920);
        assert_eq!(capture.height, 1080);
        assert!(capture.keyframe);
        assert_eq!(capture.data, PAYLOAD);
    }

    #[test]
    fn a_pid_attributed_capture_names_no_window() {
        let datagram = video(CODEC_H264, FLAG_KEYFRAME, 1, PAYLOAD);

        assert_eq!(
            parse_capture_for(&datagram, UNMAPPED_WINDOW)
                .expect("a frame parses")
                .window,
            0,
            "the pid path has no window id until the host maps the sender's pid"
        );
        assert_eq!(
            parse_capture(&datagram).expect("a frame parses").window,
            SYNTHETIC_WINDOW,
            "the 2A path still reports its synthetic window"
        );
    }

    #[test]
    fn a_reconfiguration_flag_is_not_a_keyframe() {
        let reconfig = video(CODEC_H264, FLAG_RECONFIG, 7, PAYLOAD);
        assert!(!parse_capture(&reconfig).expect("reconfig parses").keyframe);

        let both = video(CODEC_H264, FLAG_KEYFRAME | FLAG_RECONFIG, 7, PAYLOAD);
        assert!(
            parse_capture(&both)
                .expect("keyframe+reconfig parses")
                .keyframe
        );
    }

    #[test]
    fn a_short_or_non_ipc_datagram_is_refused() {
        assert!(parse_capture(&[]).is_none());
        assert!(parse_capture(&[0u8; 3]).is_none());
        assert!(
            parse_capture(&[0u8; 64]).is_none(),
            "zeroes have no IPC magic"
        );

        let mut bad_magic = video(CODEC_H264, FLAG_KEYFRAME, 1, PAYLOAD);
        bad_magic[0] ^= 0xFF;
        assert!(parse_capture(&bad_magic).is_none());

        let audio = ipc(STREAM_AUDIO, CODEC_H264, 0, 1, PAYLOAD);
        assert!(
            parse_capture(&audio).is_none(),
            "only STREAM_VIDEO carries video"
        );

        let truncated = video(CODEC_H264, FLAG_KEYFRAME, 1, PAYLOAD);
        let cut = truncated.len() - 1;
        assert!(
            parse_capture(&truncated[..cut]).is_none(),
            "the declared payload is one byte longer than the datagram"
        );
    }

    #[test]
    fn a_trailing_byte_after_the_payload_is_refused() {
        let mut datagram = video(CODEC_H264, FLAG_KEYFRAME, 1, PAYLOAD);
        datagram.push(0);

        assert!(
            parse_capture(&datagram).is_none(),
            "the datagram is longer than its declared payload"
        );
    }

    #[test]
    fn a_header_only_frame_is_refused() {
        let datagram = video(CODEC_H264, FLAG_KEYFRAME, 1, &[]);

        assert_eq!(
            datagram.len(),
            nesprotocol::IPC_HEADER_LEN,
            "the fixture is a header with no payload"
        );
        assert!(
            parse_capture(&datagram).is_none(),
            "a frame with no encoded bytes is not a frame"
        );
    }

    #[test]
    fn a_declared_length_past_the_datagram_is_refused() {
        let mut datagram = video(CODEC_H264, FLAG_KEYFRAME, 1, PAYLOAD);
        datagram[16..20].copy_from_slice(&u32::MAX.to_le_bytes());

        assert!(
            parse_capture(&datagram).is_none(),
            "a near-u32::MAX declared length is refused, not overflowed"
        );
    }

    #[test]
    fn a_frame_with_no_pixels_is_refused() {
        for (width, height) in [(0, 1080), (1920, 0), (0, 0)] {
            let datagram = encode_ipc_frame(STREAM_VIDEO, CODEC_H264, 0, 1, width, height, PAYLOAD);
            assert!(
                parse_capture(&datagram).is_none(),
                "a {width}x{height} frame describes no picture"
            );
        }
    }

    #[test]
    fn a_frame_is_mapped_to_the_registered_v4_codec_id() {
        for (ipc_codec, codec_id) in [
            (CODEC_AV1, CODEC_ID_AV1),
            (CODEC_PYROWAVE, CODEC_ID_PYROWAVE),
        ] {
            let datagram = video(ipc_codec, FLAG_KEYFRAME, 1, PAYLOAD);
            assert_eq!(
                parse_capture(&datagram).expect("frame parses").codec_id,
                codec_id
            );
        }
    }

    #[test]
    fn an_unknown_ipc_video_codec_is_refused() {
        let datagram = video(0x7E, FLAG_KEYFRAME, 1, PAYLOAD);
        assert!(parse_capture(&datagram).is_none());
    }
}
