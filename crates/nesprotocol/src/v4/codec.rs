//! v4 video codec ids, and their mapping to the v2 IPC codec byte.
//!
//! The IPC between `nescapture` and `neshub` names codecs with the v2 byte
//! (H.264 = 0, H.265 = 1, AV1 = 2, Opus = 3, PyroWave = 4). The v4 wire names
//! them with a `u16` and reserves zero for "no codec": a stream descriptor and
//! a client profile both refuse a zero codec id, because a stream that names no
//! codec is not a stream whose codec is merely unknown.
//!
//! So the two numberings are not interchangeable, and this module is the only
//! place that converts between them. An unknown codec maps to `None` in both
//! directions rather than to a guessed id — a receiver that picked the nearest
//! codec would decode bytes with the wrong decoder and show noise.

/// H.264, the v4 id. Not the IPC byte (which is 0).
pub const CODEC_ID_H264: u16 = 1;
/// H.265, the v4 id. Not the IPC byte (which is 1).
pub const CODEC_ID_H265: u16 = 2;
/// AV1, the v4 id. Not the IPC byte (which is 2).
pub const CODEC_ID_AV1: u16 = 3;
/// PyroWave, the preferred LAN-only codec.
///
/// Registered here so the id is reserved and the IPC mapping is total for every
/// codec the layer can emit. Plan 2A does not implement v4 PyroWave framing or
/// a v4 PyroWave decoder, so its pre-encoded encode factory refuses a PyroWave
/// profile explicitly; it must not fall back to H.264 and pretend the bytes are
/// something else. The number coincides with the IPC byte by accident of
/// history, not because the two numberings are the same.
pub const CODEC_ID_PYROWAVE: u16 = 4;

/// The v4 id for an IPC codec byte, or `None` if the IPC names no video codec.
///
/// `CODEC_OPUS` is a real IPC codec with no video id, so it is refused here
/// rather than mapped to something arbitrary.
pub fn codec_id_from_ipc(codec: u8) -> Option<u16> {
    match codec {
        crate::CODEC_H264 => Some(CODEC_ID_H264),
        crate::CODEC_H265 => Some(CODEC_ID_H265),
        crate::CODEC_AV1 => Some(CODEC_ID_AV1),
        crate::CODEC_PYROWAVE => Some(CODEC_ID_PYROWAVE),
        _ => None,
    }
}

/// The IPC codec byte for a v4 id, or `None` if this build does not know it.
///
/// Used where a v4-side decision has to be handed back to the layer, such as an
/// encoder settings change.
pub fn ipc_codec_from_id(codec_id: u16) -> Option<u8> {
    match codec_id {
        CODEC_ID_H264 => Some(crate::CODEC_H264),
        CODEC_ID_H265 => Some(crate::CODEC_H265),
        CODEC_ID_AV1 => Some(crate::CODEC_AV1),
        CODEC_ID_PYROWAVE => Some(crate::CODEC_PYROWAVE),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CODEC_AV1, CODEC_H264, CODEC_H265, CODEC_OPUS, CODEC_PYROWAVE};

    #[test]
    fn v4_codec_ids_are_nonzero_and_round_trip_to_ipc_including_pyrowave() {
        let pairs = [
            (CODEC_H264, CODEC_ID_H264),
            (CODEC_H265, CODEC_ID_H265),
            (CODEC_AV1, CODEC_ID_AV1),
            (CODEC_PYROWAVE, CODEC_ID_PYROWAVE),
        ];

        for (ipc, codec_id) in pairs {
            assert_ne!(codec_id, 0, "IPC codec {ipc} must not map to the zero id");
            assert_eq!(codec_id_from_ipc(ipc), Some(codec_id));
            assert_eq!(ipc_codec_from_id(codec_id), Some(ipc));
        }

        assert_eq!(CODEC_ID_H264, 1);
        assert_eq!(CODEC_ID_H265, 2);
        assert_eq!(CODEC_ID_AV1, 3);
        assert_eq!(CODEC_ID_PYROWAVE, 4);
    }

    #[test]
    fn an_unknown_ipc_codec_or_v4_id_is_refused() {
        assert_eq!(codec_id_from_ipc(0xFF), None);
        assert_eq!(
            codec_id_from_ipc(CODEC_OPUS),
            None,
            "Opus is audio; it has no video codec id"
        );

        assert_eq!(ipc_codec_from_id(0), None, "id 0 names no codec");
        assert_eq!(ipc_codec_from_id(5), None);
        assert_eq!(ipc_codec_from_id(u16::MAX), None);
    }
}
