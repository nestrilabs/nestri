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
/// nothing else: a zero size is an error, never a default, and the same
/// PyroWave and zero-bitrate refusals as the single-window path apply. The
/// codec id must be one this build knows; the host remains the authority for
/// whether it can produce it, and this never substitutes another codec.
pub fn presenter_profile(
    codec_id: u16,
    spec: &WindowSpec,
    bitrate_kbps: u32,
) -> anyhow::Result<ClientProfile> {
    crate::v4::checked_profile(codec_id, spec.width, spec.height, bitrate_kbps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::codec::{CODEC_ID_H264, CODEC_ID_PYROWAVE};

    fn spec(id: u64, width: u32, height: u32) -> WindowSpec {
        WindowSpec { id, width, height }
    }

    #[test]
    fn a_presenter_profile_uses_its_own_window_size() {
        let profile = presenter_profile(CODEC_ID_H264, &spec(7, 1280, 720), 4_000)
            .expect("a planned window negotiates");
        assert_eq!((profile.width, profile.height), (1280, 720));
    }

    /// The per-window profile applies the single-window policy: PyroWave, a
    /// zero bitrate and an uncommitted picture size are all refused. A zero
    /// size in particular is never replaced by 1920x1080.
    #[test]
    fn a_presenter_profile_refuses_pyrowave_zero_bitrate_and_no_picture() {
        assert!(
            presenter_profile(CODEC_ID_PYROWAVE, &spec(7, 1280, 720), 4_000).is_err(),
            "the host cannot produce PyroWave yet"
        );
        assert!(
            presenter_profile(CODEC_ID_H264, &spec(7, 1280, 720), 0).is_err(),
            "a zero bitrate names no budget"
        );
        assert!(
            presenter_profile(CODEC_ID_H264, &spec(9, 0, 720), 4_000).is_err(),
            "a zero width is not a picture"
        );
        assert!(
            presenter_profile(CODEC_ID_H264, &spec(9, 1280, 0), 4_000).is_err(),
            "a zero height is not a picture"
        );
        assert!(
            presenter_profile(0, &spec(7, 1280, 720), 4_000).is_err(),
            "a codec id this build does not know is never substituted"
        );
    }

    /// The pure part of the dial path: the helper never falls back to
    /// `config.window_size`. The session config must name the same picture as
    /// the profile the presenter passes, or it is refused before anything is
    /// spawned.
    #[test]
    fn a_session_config_cannot_silently_choose_a_different_picture() {
        let profile = presenter_profile(CODEC_ID_H264, &spec(7, 1280, 720), 4_000)
            .expect("a planned window negotiates");

        assert!(
            crate::v4::check_presenter_picture(Some((1280, 720)), &profile).is_ok(),
            "the matching spec size is dialled"
        );
        assert!(
            crate::v4::check_presenter_picture(None, &profile).is_ok(),
            "no config size keeps the single-window default path"
        );
        assert!(
            crate::v4::check_presenter_picture(Some((1920, 1080)), &profile).is_err(),
            "the single-window default cannot replace a planned 1280x720 picture"
        );
        assert!(
            crate::v4::check_presenter_picture(Some((640, 480)), &profile).is_err(),
            "no other size can replace the planned picture"
        );
    }
}
