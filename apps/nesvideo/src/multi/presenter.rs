//! One presenter's decoder and v4 session.
//!
//! A presenter owns a native window and its renderer; this module owns the pair
//! that feeds that renderer: the decode thread and the v4 session driver. The
//! split is deliberate. `NestriApp` keeps its `Reconstructor` for overlay and
//! resize, and a multi-window presenter keeps its own, so the renderer is never
//! moved into (or duplicated by) the session helper.

use nesprotocol::v4::control::ClientProfile;

use crate::multi::plan::WindowSpec;

pub use crate::v4::{PresenterSession, start_presenter_session};

/// The v4 profile for one presented window.
///
/// The width and height are [`WindowSpec`]'s committed picture size and
/// nothing else. A zero size is a caller error — `plan_windows` refuses such a
/// window before a presenter exists — so it fails loudly here rather than
/// silently negotiating a default that disagrees with the window it presents.
/// The codec id is carried through as given: the host is the authority that
/// refuses a codec it does not produce, and this never substitutes another.
pub fn presenter_profile(codec_id: u16, spec: &WindowSpec, bitrate_kbps: u32) -> ClientProfile {
    assert!(
        spec.width > 0 && spec.height > 0,
        "window {} has no picture size ({}x{})",
        spec.id,
        spec.width,
        spec.height
    );
    crate::v4::profile_parts(codec_id, spec.width, spec.height, bitrate_kbps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::codec::CODEC_ID_H264;

    #[test]
    fn a_presenter_profile_uses_its_own_window_size() {
        let spec = WindowSpec {
            id: 7,
            width: 1280,
            height: 720,
        };
        let profile = presenter_profile(CODEC_ID_H264, &spec, 4_000);
        assert_eq!((profile.width, profile.height), (1280, 720));
    }

    /// A window whose size the host never committed is a caller error, not an
    /// invitation to negotiate the single-window default.
    #[test]
    #[should_panic(expected = "window 9 has no picture size")]
    fn a_presenter_profile_refuses_a_window_without_a_picture() {
        let spec = WindowSpec {
            id: 9,
            width: 0,
            height: 720,
        };
        let _ = presenter_profile(CODEC_ID_H264, &spec, 4_000);
    }
}
