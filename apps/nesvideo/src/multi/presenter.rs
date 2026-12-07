//! One presenter's decoder and v4 session.
//!
//! A presenter owns a native window and its renderer; this module owns the pair
//! that feeds that renderer: the decode thread and the v4 session driver. The
//! split is deliberate. `NestriApp` keeps its `Reconstructor` for overlay and
//! resize, and a multi-window presenter keeps its own, so the renderer is never
//! moved into (or duplicated by) the session helper.
//!
//! A multi-window presenter supervises its own streaming connection. One
//! presenter's transport failure re-dials that presenter with a bounded
//! backoff; it never sets the app-level stop, so a sibling keeps its session,
//! its window and its profile. A terminal end (a missing explicit window, a
//! host refusal, an explicit window close) and an exhausted retry budget set
//! only this presenter's stop, which `about_to_wait` turns into closing exactly
//! this window.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use nesprotocol::v4::control::{AUDIO_LAYOUT_STEREO, ClientProfile};
use winit::window::Window;

use crate::multi::plan::WindowSpec;
use crate::v4::{
    PresenterDecoder, SessionEnd, V4SessionConfig, V4SessionHandle, checked_profile, run_session,
    spawn_presenter_decoder, v4_id_from_codec,
};

pub use crate::v4::{PresenterSession, start_presenter_session};

/// How many re-dials follow a transport failure before this presenter closes.
///
/// Three re-dials means at most four connections per failure episode; a stream
/// already assigned resets the episode, so a long-lived presenter that drops
/// once every few minutes keeps re-dialing.
const MAX_RETRIES: usize = 3;

/// The delay before each re-dial, indexed by the number already made.
const RETRY_BACKOFF: [Duration; MAX_RETRIES] = [
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(2),
];

/// Bound on re-dials caused by a streaming catalog replay that disagrees with
/// the planned picture. The corrected profile should match on the next dial;
/// this only stops a host that keeps changing its mind.
const MAX_REPROFILES: usize = MAX_RETRIES;

/// The delay before the next transport re-dial, or `None` when the budget is
/// spent. `failures` is the number of failures already retried in this episode.
pub(crate) fn next_retry(failures: usize) -> Option<Duration> {
    RETRY_BACKOFF.get(failures).copied()
}

/// The v4 profile for one presented window.
///
/// The width and height are [`WindowSpec`]'s committed picture size and
/// nothing else: a zero size is an error, never a default, and the same
/// PyroWave and zero-bitrate refusals as the single-window path apply. The
/// codec id must be one this build knows; the host remains the authority for
/// whether it can produce it, and this never substitutes another codec.
///
/// `audio_owner` is the app's one-owner decision: only the owner advertises
/// stereo, so only the owner is assigned the session mix. Every sibling
/// advertises `0`, which is what stops the host fanning one mix out to N
/// connections that would each play it.
pub fn presenter_profile(
    codec_id: u16,
    spec: &WindowSpec,
    bitrate_kbps: u32,
    audio_owner: bool,
) -> anyhow::Result<ClientProfile> {
    crate::v4::checked_profile(
        codec_id,
        spec.width,
        spec.height,
        bitrate_kbps,
        if audio_owner { AUDIO_LAYOUT_STEREO } else { 0 },
    )
}

/// Start one presenter with its own retrying supervisor.
///
/// The decoder is built once and survives re-dials; each attempt gets a clone
/// of the encoded-unit channel, so a failed attempt never closes the decoder's
/// input. The returned [`PresenterSession`] is the same type the single-window
/// path returns, so the app has one shutdown path.
pub(crate) fn start_supervised_presenter_session(
    config: V4SessionConfig,
    profile: ClientProfile,
    window: Arc<Window>,
    decode_device: Option<nesrecon::SharedVulkanDevice>,
    runtime: &tokio::runtime::Handle,
    stop: Arc<AtomicBool>,
) -> anyhow::Result<PresenterSession> {
    crate::v4::check_presenter_picture(config.window_size, &profile)?;
    crate::v4::check_presenter_audio(config.audio_owner, &profile)?;

    let PresenterDecoder {
        decode,
        decode_counts,
        encoded,
        idr,
    } = spawn_presenter_decoder(window.clone(), decode_device)?;

    let (commands_tx, commands_rx) = tokio::sync::mpsc::unbounded_channel();
    let queued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (control_event_tx, control_events) =
        tokio::sync::mpsc::channel(crate::v4::CONTROL_EVENT_QUEUE);
    let picture_size = Arc::new(AtomicU64::new(
        config
            .window_size
            .map(|(width, height)| crate::v4::pack_picture_size(width, height))
            .unwrap_or(0),
    ));
    let selected_window = Arc::new(AtomicU64::new(config.window.unwrap_or(0)));

    let task = runtime.spawn(supervise(
        config,
        profile,
        encoded,
        idr,
        Some(commands_rx),
        queued.clone(),
        control_event_tx,
        picture_size.clone(),
        selected_window.clone(),
        stop,
        window,
        decode_counts,
    ));

    Ok(PresenterSession {
        decode,
        session: V4SessionHandle::from_task(
            task,
            commands_tx.clone(),
            queued,
            picture_size,
            selected_window,
        ),
        commands: commands_tx,
        control_events,
    })
}

/// Re-dial one presenter until it ends, its budget is spent, or its window
/// stops.
///
/// A retryable transport end consumes one attempt; a stream assignment resets
/// the budget, so "the connection dropped after working" is a fresh episode. A
/// replayed-picture mismatch reconfigures the profile and re-dials without
/// consuming that budget; it is a correction, not a failure. Every terminal end
/// (and an exhausted budget) sets only this presenter's stop.
async fn supervise(
    mut config: V4SessionConfig,
    mut profile: ClientProfile,
    encoded: tokio::sync::mpsc::Sender<(Vec<u8>, nesrecon::VideoCodec)>,
    mut idr: tokio::sync::mpsc::Receiver<()>,
    mut commands: Option<tokio::sync::mpsc::UnboundedReceiver<crate::v4::SessionCommand>>,
    queued: Arc<std::sync::atomic::AtomicUsize>,
    control_events: tokio::sync::mpsc::Sender<nesprotocol::v4::control::ControlMessage>,
    picture_size: Arc<AtomicU64>,
    selected_window: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    window: Arc<Window>,
    decode_counts: Arc<nesrecon::FrameCounts>,
) {
    let mut retries = 0usize;
    let mut reprofiles = 0usize;

    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let end = run_session(
            &config,
            profile.clone(),
            encoded.clone(),
            &mut idr,
            &mut commands,
            &queued,
            control_events.clone(),
            &picture_size,
            &selected_window,
            stop.clone(),
            window.clone(),
            decode_counts.clone(),
            // This presenter owns one window among siblings: a selection
            // failure closes it, never the process.
            false,
        )
        .await;

        match end {
            SessionEnd::Stopped => return,
            SessionEnd::Reprofile { width, height } => {
                if reprofiles >= MAX_REPROFILES {
                    tracing::error!(
                        width,
                        height,
                        "the streaming catalog kept replaying a different picture; closing this presenter"
                    );
                    break;
                }
                reprofiles += 1;
                picture_size.store(
                    crate::v4::pack_picture_size(width, height),
                    Ordering::Relaxed,
                );
                config.window_size = Some((width, height));
                match checked_profile(
                    v4_id_from_codec(config.codec),
                    width,
                    height,
                    config.bitrate_kbps,
                    config.audio_layouts(),
                ) {
                    Ok(corrected) => {
                        tracing::info!(
                            width,
                            height,
                            "re-dialing this presenter at the replayed picture"
                        );
                        profile = corrected;
                    }
                    Err(error) => {
                        tracing::error!("presenter replay profile: {error:#}");
                        break;
                    }
                }
            }
            SessionEnd::Retryable { assigned, reason } => {
                if assigned {
                    // A working stream that later dropped starts a new
                    // episode; only an unassigned connection accumulates.
                    retries = 0;
                }
                let Some(delay) = next_retry(retries) else {
                    tracing::error!(
                        attempts = retries + 1,
                        reason,
                        "presenter transport failed; retry budget spent, closing only this window"
                    );
                    break;
                };
                retries += 1;
                tracing::warn!(
                    attempt = retries,
                    delay_ms = delay.as_millis() as u64,
                    reason,
                    "presenter transport failed; re-dialing this window"
                );
                tokio::time::sleep(delay).await;
            }
            SessionEnd::Terminal { reason } => {
                tracing::error!(
                    reason,
                    "presenter ended for a reason a re-dial cannot fix; closing only this window"
                );
                break;
            }
        }
    }

    // Only this presenter's stop. `about_to_wait` closes exactly the windows
    // whose own stop is set, so a sibling keeps its session.
    stop.store(true, Ordering::SeqCst);
    window.request_redraw();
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
        let profile = presenter_profile(CODEC_ID_H264, &spec(7, 1280, 720), 4_000, true)
            .expect("a planned window negotiates");
        assert_eq!((profile.width, profile.height), (1280, 720));
    }

    /// Exactly one presenter may advertise the mix: the owner says stereo at
    /// the handshake, and every other presenter advertises no layout at all so
    /// the host never assigns it audio.
    #[test]
    fn only_the_audio_owner_presenter_advertises_stereo() {
        let owner = presenter_profile(CODEC_ID_H264, &spec(7, 1280, 720), 4_000, true)
            .expect("the owner negotiates");
        assert_eq!(owner.audio_layouts, AUDIO_LAYOUT_STEREO);

        let sibling = presenter_profile(CODEC_ID_H264, &spec(8, 1280, 720), 4_000, false)
            .expect("a sibling negotiates");
        assert_eq!(sibling.audio_layouts, 0);
        assert!(
            !nesprotocol::v4::control::supports_audio_layout(sibling.audio_layouts, 1),
            "a non-owner must never be assigned the mix"
        );
    }

    /// The profile and its session config must agree about audio, or the
    /// presenter would either play silence or accept a second copy of the mix.
    #[test]
    fn a_presenter_profile_and_its_config_must_agree_about_audio() {
        let owner = presenter_profile(CODEC_ID_H264, &spec(7, 1280, 720), 4_000, true)
            .expect("the owner negotiates");
        assert!(crate::v4::check_presenter_audio(true, &owner).is_ok());
        assert!(crate::v4::check_presenter_audio(false, &owner).is_err());

        let sibling = presenter_profile(CODEC_ID_H264, &spec(8, 1280, 720), 4_000, false)
            .expect("a sibling negotiates");
        assert!(crate::v4::check_presenter_audio(false, &sibling).is_ok());
        assert!(crate::v4::check_presenter_audio(true, &sibling).is_err());
    }

    /// The per-window profile applies the single-window policy: PyroWave, a
    /// zero bitrate and an uncommitted picture size are all refused. A zero
    /// size in particular is never replaced by 1920x1080.
    #[test]
    fn a_presenter_profile_refuses_pyrowave_zero_bitrate_and_no_picture() {
        assert!(
            presenter_profile(CODEC_ID_PYROWAVE, &spec(7, 1280, 720), 4_000, true).is_err(),
            "the host cannot produce PyroWave yet"
        );
        assert!(
            presenter_profile(CODEC_ID_H264, &spec(7, 1280, 720), 0, true).is_err(),
            "a zero bitrate names no budget"
        );
        assert!(
            presenter_profile(CODEC_ID_H264, &spec(9, 0, 720), 4_000, true).is_err(),
            "a zero width is not a picture"
        );
        assert!(
            presenter_profile(CODEC_ID_H264, &spec(9, 1280, 0), 4_000, true).is_err(),
            "a zero height is not a picture"
        );
        assert!(
            presenter_profile(0, &spec(7, 1280, 720), 4_000, true).is_err(),
            "a codec id this build does not know is never substituted"
        );
    }

    /// The pure part of the dial path: the helper never falls back to
    /// `config.window_size`. The session config must name the same picture as
    /// the profile the presenter passes, or it is refused before anything is
    /// spawned.
    #[test]
    fn a_session_config_cannot_silently_choose_a_different_picture() {
        let profile = presenter_profile(CODEC_ID_H264, &spec(7, 1280, 720), 4_000, true)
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

    /// Three re-dials, then the presenter's own stop. The delay sequence is
    /// the bounded backoff the supervisor promises, and `None` is what turns an
    /// exhausted budget into closing only this window.
    #[test]
    fn a_presenters_retry_budget_is_three_backed_off_redials() {
        assert_eq!(next_retry(0), Some(Duration::from_millis(250)));
        assert_eq!(next_retry(1), Some(Duration::from_secs(1)));
        assert_eq!(next_retry(2), Some(Duration::from_secs(2)));
        assert_eq!(
            next_retry(3),
            None,
            "a fourth dial is refused; the presenter closes instead"
        );
    }
}
