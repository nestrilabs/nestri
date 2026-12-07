//! The catalog connection: one v4 client that follows the host's window list.
//!
//! A multi-window presenter owns one streaming connection per window, and each
//! of those connections has a profile fixed at its handshake. The catalog is
//! neither: it is the host's changing list of windows, and it has to stay open
//! for as long as presentation runs. This module keeps one extra [`V4Client`]
//! for that, greets the host with a profile that is valid for a catalog read,
//! and decodes the four catalog messages the host sends into [`CatalogUpdate`].
//!
//! The connection never selects a window. [`V4Client::next`] delivers catalog
//! events without a subscription, so a catalog connection sends its handshake
//! and nothing else: there is no selection here, no unsubscribe and no
//! keyframe request. That is what makes it safe to keep beside the presenters:
//! its only effect on them is the update it hands the app, and its failure is
//! a read error the app can report without touching a presenter.
//!
//! [`CatalogConnection::next`] ignores media (`Frame`/`Audio`): those belong to
//! the per-window presenters, which have their own subscriptions. A clean
//! close is `Ok(None)` and latches: later reads keep returning `Ok(None)`
//! without polling a finished connection. A typed host refusal is terminal and
//! is returned as an `Err`; a broken read stays an `Err` too, so the app can
//! tell a host that left from one that refused or broke.
//!
//! Initial discovery is not this type's job. The wire has no catalog-complete
//! marker, so the first snapshot is read with the existing quiet-gap settle in
//! [`crate::v4::fetch_catalog`]. A [`CatalogConnection`] is the follow-up
//! connection that stays open for later window open, change, close and primary
//! messages; it does not reimplement the settle.

use crate::v4::{V4_DEFAULT_BITRATE_KBPS, profile_parts};
use anyhow::{Context, bail};
use nesclient::NestriTicket;
use nesclient::v4::{V4Client, V4Event};
use nesprotocol::v4::codec::CODEC_ID_H264;
use nesprotocol::v4::control::{ClientProfile, ControlMessage, WindowInfo};
use nesprotocol::v4::ids::WindowId;

/// The picture a catalog connection's handshake names.
///
/// The profile is mandatory at the handshake, but a catalog connection
/// subscribes to no window, so this size describes nothing that will be
/// decoded. The single-window defaults keep it a picture the host already
/// accepts instead of a zero size it would refuse.
const CATALOG_WIDTH: u32 = 1920;
const CATALOG_HEIGHT: u32 = 1080;

/// One change to the host's window catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogUpdate {
    /// A window entered the catalog.
    Opened(WindowInfo),
    /// A catalogued window's metadata changed.
    Changed(WindowInfo),
    /// A window left the catalog.
    Closed(WindowId),
    /// The host's primary-window hint moved, or was cleared.
    Primary(Option<WindowId>),
}

/// The profile a catalog connection says hello with.
///
/// A v4 host gates every subscription on the handshake and refuses a profile
/// with no picture, so even a read-only connection needs one. H.264 at the
/// single-window defaults is a shape every v4 host accepts; nothing is ever
/// decoded at it because the connection never selects a window.
///
/// The audio mask is deliberately `0`. The host assigns the session mix to
/// every client whose profile includes stereo; a catalog connection has no
/// sink, so advertising stereo would make the host send a second copy of the
/// mix for nothing (and, before this, play it twice in a multi-window run).
pub fn catalog_profile() -> ClientProfile {
    profile_parts(
        CODEC_ID_H264,
        CATALOG_WIDTH,
        CATALOG_HEIGHT,
        V4_DEFAULT_BITRATE_KBPS,
        0,
    )
}

/// The update one control message carries, or `None` when it is not a catalog
/// message.
///
/// The four host-originated catalog messages map one-to-one onto
/// [`CatalogUpdate`]. Everything else on the control stream — reports, stream
/// assignments, refusals — is not a change to the window list and is ignored
/// here; the app decides what a refusal means, not this mapping.
pub fn catalog_update(message: ControlMessage) -> Option<CatalogUpdate> {
    match message {
        ControlMessage::WindowOpened(info) => Some(CatalogUpdate::Opened(info)),
        ControlMessage::WindowChanged(info) => Some(CatalogUpdate::Changed(info)),
        ControlMessage::WindowClosed(window) => Some(CatalogUpdate::Closed(window)),
        ControlMessage::PrimaryChanged(window) => Some(CatalogUpdate::Primary(window)),
        _ => None,
    }
}

/// What one transport event means to a catalog reader.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CatalogRead {
    /// The event carried a catalog change.
    Update(CatalogUpdate),
    /// Media or another control message: not a catalog change.
    Ignore,
    /// The host refused the connection. Terminal: `next` returns the refusal,
    /// it does not keep reading a connection the host has already rejected.
    Refused { code: u16, message: String },
    /// The connection ended cleanly.
    End,
}

/// Decode one transport event for a catalog reader.
///
/// Exhaustive on purpose: a new `V4Event` variant has to be classified here
/// rather than silently falling into "ignore". A host refusal is a status the
/// transport has already taken from the session, not one of the four catalog
/// messages; it is classified as a terminal refusal so `next` cannot wait on a
/// connection the host has already rejected.
fn read_event(event: V4Event) -> CatalogRead {
    match event {
        V4Event::Refused(status) => CatalogRead::Refused {
            code: status.refusal.code(),
            message: status.message,
        },
        V4Event::Catalog(message) => match catalog_update(message) {
            Some(update) => CatalogRead::Update(update),
            None => CatalogRead::Ignore,
        },
        V4Event::Frame { .. } | V4Event::Audio { .. } => CatalogRead::Ignore,
        // This connection only browses the catalog; it holds no lease and has
        // no control UI, so a lease message is not a catalog change.
        V4Event::Control(_) => CatalogRead::Ignore,
        V4Event::Closed => CatalogRead::End,
    }
}

/// The event source a catalog connection reads.
///
/// Production is [`V4Client`]; the tests use a fake so refusal, close and
/// failure paths can be exercised without a live endpoint. Private on purpose:
/// a catalog connection has no other way to talk to a host, so it cannot grow
/// a send or selection path without changing this trait.
trait CatalogSource {
    async fn next_event(&mut self) -> anyhow::Result<V4Event>;
}

impl CatalogSource for V4Client {
    async fn next_event(&mut self) -> anyhow::Result<V4Event> {
        self.next().await
    }
}

/// One long-lived v4 connection that follows the host's catalog.
///
/// `S` is the event source: [`V4Client`] in production, a fake in tests. It
/// defaults so callers name `CatalogConnection` and never see the seam.
/// The connection owns no presenter, stop flag or window; a failed read is
/// only a value for its caller.
pub struct CatalogConnection<S = V4Client> {
    source: S,
    profile: ClientProfile,
    /// Set once the source reported a clean end. A finished connection is not
    /// polled again: later reads are `Ok(None)` by definition.
    ended: bool,
}

impl<S> CatalogConnection<S> {
    fn new(source: S, profile: ClientProfile) -> Self {
        Self {
            source,
            profile,
            ended: false,
        }
    }
}

impl CatalogConnection<V4Client> {
    /// Dial the host and say hello with `profile`.
    ///
    /// The profile is required by the handshake, not by the catalog read; its
    /// picture need not match any presented window. No window is selected, so
    /// the host replays its catalog and then keeps the connection for later
    /// window open, change, close and primary messages.
    ///
    /// The initial plan does not come from here: a first snapshot needs the
    /// quiet-gap settle in [`crate::v4::fetch_catalog`]. This connection starts
    /// after that snapshot and carries the follow-up changes.
    pub async fn open(ticket: &NestriTicket, profile: ClientProfile) -> anyhow::Result<Self> {
        let client = V4Client::connect(ticket, profile.clone())
            .await
            .context("could not open the v4 catalog connection")?;
        Ok(Self::new(client, profile))
    }
}

// The source seam is private on purpose: callers use the default `V4Client`
// and cannot name another source, so the private bound is the seal.
#[allow(private_bounds)]
impl<S: CatalogSource> CatalogConnection<S> {
    /// The profile this connection greeted the host with, for a reconnect.
    pub fn profile(&self) -> &ClientProfile {
        &self.profile
    }

    /// Read the next catalog change.
    ///
    /// Media is ignored: a catalog connection has no subscription, so a frame
    /// or audio datagram is not for it. `Ok(None)` means the connection ended
    /// cleanly and is latched, so later calls return `Ok(None)` without
    /// polling. A typed host refusal and a broken read are both errors; either
    /// one leaves every presenter exactly as it was, because this type owns no
    /// presenter, no stop flag and no window.
    pub async fn next(&mut self) -> anyhow::Result<Option<CatalogUpdate>> {
        if self.ended {
            return Ok(None);
        }
        loop {
            match read_event(self.source.next_event().await?) {
                CatalogRead::Update(update) => return Ok(Some(update)),
                CatalogRead::Ignore => continue,
                CatalogRead::Refused { code, message } => {
                    bail!("the v4 host refused the catalog connection (code {code}): {message}")
                }
                CatalogRead::End => {
                    self.ended = true;
                    return Ok(None);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use nesclient::v4::{ClientInput, ClientOutput, ClientSession, HostRefusal, Refusal};
    use nesprotocol::v4::codec::CODEC_ID_H264;
    use nesprotocol::v4::control::{CaptureSources, WindowRole};
    use nesprotocol::v4::errors::INVALID_PROFILE;
    use nesprotocol::v4::media::{MEDIA_VERSION, MediaHeader, MediaKind};
    use nesprotocol::v4::wire::encode_envelope;

    fn window(id: WindowId, primary: bool) -> WindowInfo {
        WindowInfo {
            id,
            title: format!("window {id}"),
            app_id: None,
            role: WindowRole::Regular,
            width: 1280,
            height: 720,
            focused: false,
            fullscreen: false,
            primary,
            sources: CaptureSources::COMPOSITOR,
            has_overlays: false,
        }
    }

    fn media_header() -> MediaHeader {
        MediaHeader {
            version: MEDIA_VERSION,
            kind: MediaKind::Video,
            flags: 0,
            reserved: 0,
            stream_id: 1,
            frame_seq: 1,
            packet_index: 0,
            packet_count: 1,
            sent_us: 0,
            ext_len: 0,
        }
    }

    /// A catalog source scripted for one test, counting how often it was
    /// polled. `CatalogSource` is the only thing a connection can do with it.
    struct FakeCatalog {
        events: VecDeque<anyhow::Result<V4Event>>,
        polls: usize,
    }

    impl FakeCatalog {
        fn new(events: Vec<anyhow::Result<V4Event>>) -> Self {
            Self {
                events: events.into(),
                polls: 0,
            }
        }
    }

    impl CatalogSource for FakeCatalog {
        async fn next_event(&mut self) -> anyhow::Result<V4Event> {
            self.polls += 1;
            self.events
                .pop_front()
                .unwrap_or_else(|| Err(anyhow::anyhow!("the fake catalog is exhausted")))
        }
    }

    /// A stand-in for the presenter set the app keeps beside the catalog: a
    /// count of running windows and the app stop flag. Nothing here is
    /// reachable from a `CatalogConnection`; the test asserts the fixture is
    /// unchanged after a failed read.
    struct RunningPresenters {
        windows: usize,
        stop: Arc<AtomicBool>,
    }

    impl RunningPresenters {
        fn running(windows: usize) -> Self {
            Self {
                windows,
                stop: Arc::new(AtomicBool::new(false)),
            }
        }

        fn snapshot(&self) -> (usize, bool) {
            (self.windows, self.stop.load(Ordering::SeqCst))
        }
    }

    fn session_outputs(messages: &[ControlMessage]) -> Vec<ClientOutput> {
        let mut session = ClientSession::new(catalog_profile());
        let mut outputs = Vec::new();
        for message in messages {
            let envelope = message.encode().expect("a catalog message encodes");
            let mut bytes = Vec::new();
            encode_envelope(&mut bytes, &envelope).expect("the envelope encodes");
            outputs.extend(
                session
                    .handle(ClientInput::ControlBytes(bytes))
                    .expect("a catalog message is accepted")
                    .outputs,
            );
        }
        outputs
    }

    /// The production half of this module, with comments removed, so a scan
    /// sees code and not prose. The test module itself is excluded: its
    /// assertions name the forbidden calls on purpose.
    fn production_code() -> String {
        let source = include_str!("catalog.rs");
        let code = source.split("#[cfg(test)]").next().unwrap_or(source);
        code.lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// A catalog connection only says hello. Applying the four catalog
    /// messages to a session with no selection produces no control output,
    /// and the module has no call that could select a window: `next` reads.
    #[test]
    fn a_catalog_connection_never_emits_a_subscribe() {
        let outputs = session_outputs(&[
            ControlMessage::WindowOpened(window(7, true)),
            ControlMessage::WindowChanged(window(7, false)),
            ControlMessage::PrimaryChanged(Some(7)),
            ControlMessage::WindowClosed(7),
        ]);
        assert!(
            !outputs.iter().any(|output| matches!(
                output,
                ClientOutput::Subscribe { .. } | ClientOutput::Unsubscribe { .. }
            )),
            "a catalog reader selects nothing: {outputs:?}"
        );
        assert!(
            outputs.is_empty(),
            "applying catalog metadata answers with no control: {outputs:?}"
        );

        let source = production_code();
        for forbidden in [
            ".select(",
            ".resubscribe(",
            "ClientOutput::Subscribe",
            "ControlMessage::Subscribe",
        ] {
            assert!(
                !source.contains(forbidden),
                "the catalog connection must not contain `{forbidden}`"
            );
        }
    }

    #[test]
    fn a_new_window_is_reported_as_opened() {
        let info = window(7, true);
        assert_eq!(
            catalog_update(ControlMessage::WindowOpened(info.clone())),
            Some(CatalogUpdate::Opened(info))
        );
    }

    #[test]
    fn a_changed_window_is_reported_as_changed() {
        let info = window(7, false);
        assert_eq!(
            catalog_update(ControlMessage::WindowChanged(info.clone())),
            Some(CatalogUpdate::Changed(info))
        );
    }

    #[test]
    fn a_closed_window_is_reported_as_closed() {
        assert_eq!(
            catalog_update(ControlMessage::WindowClosed(7)),
            Some(CatalogUpdate::Closed(7))
        );
    }

    #[test]
    fn a_primary_change_is_reported_as_primary() {
        assert_eq!(
            catalog_update(ControlMessage::PrimaryChanged(Some(7))),
            Some(CatalogUpdate::Primary(Some(7)))
        );
        assert_eq!(
            catalog_update(ControlMessage::PrimaryChanged(None)),
            Some(CatalogUpdate::Primary(None)),
            "a cleared primary is a primary update, not silence"
        );
    }

    #[test]
    fn a_non_catalog_message_is_not_an_update() {
        assert_eq!(
            catalog_update(ControlMessage::BitrateUpdate {
                window: 7,
                bitrate_kbps: 4_000,
            }),
            None
        );
        assert_eq!(
            catalog_update(ControlMessage::Error {
                code: 1,
                message: "not a catalog change".to_owned(),
            }),
            None
        );
    }

    /// Media belongs to the per-window presenters; the catalog reader skips
    /// it. A clean close is the end of the read, not a failure.
    #[test]
    fn media_is_ignored_and_a_close_ends_the_catalog() {
        let frame = V4Event::Frame {
            window: 7,
            stream: 1,
            header: media_header(),
            extensions: Vec::new(),
            data: vec![1, 2, 3],
        };
        let mut audio_header = media_header();
        audio_header.kind = MediaKind::Audio;
        audio_header.stream_id = 2;
        let audio = V4Event::Audio {
            stream: 2,
            header: audio_header,
            extensions: Vec::new(),
            data: Vec::new(),
        };

        assert_eq!(read_event(frame), CatalogRead::Ignore);
        assert_eq!(read_event(audio), CatalogRead::Ignore);
        assert_eq!(read_event(V4Event::Closed), CatalogRead::End);
        assert_eq!(
            read_event(V4Event::Catalog(ControlMessage::WindowOpened(window(
                7, true
            )))),
            CatalogRead::Update(CatalogUpdate::Opened(window(7, true)))
        );
    }

    /// A typed host refusal (for example a refused hello) is not an ordinary
    /// message to skip: the transport delivers it as `V4Event::Refused`, and
    /// `next` returns the refusal instead of polling a connection the host has
    /// already rejected.
    #[tokio::test]
    async fn a_host_refusal_is_terminal() {
        let refusal = HostRefusal {
            refusal: Refusal::InvalidProfile,
            message: "the profile is not one this host produces".to_owned(),
            window: None,
        };
        let mut connection = CatalogConnection::new(
            FakeCatalog::new(vec![Ok(V4Event::Refused(refusal))]),
            catalog_profile(),
        );

        let error = connection
            .next()
            .await
            .expect_err("a refused catalog connection is an error");

        let message = format!("{error:#}");
        assert!(
            message.contains(&INVALID_PROFILE.to_string()),
            "the refusal code is reported: {message}"
        );
        assert!(
            message.contains("the profile is not one this host produces"),
            "the host's message is reported: {message}"
        );
        assert_eq!(
            connection.source.polls, 1,
            "the refusal is terminal, not skipped and re-polled"
        );
    }

    /// A broken read is returned to its caller while the presenter set and the
    /// app stop flag keep running. The fake source is the only thing the
    /// connection can reach; a failure cannot stop a presenter it never sees.
    #[tokio::test]
    async fn a_catalog_failure_is_returned_and_does_not_touch_presenters() {
        let presenters = RunningPresenters::running(2);
        let before = presenters.snapshot();

        let mut connection = CatalogConnection::new(
            FakeCatalog::new(vec![Err(anyhow::anyhow!("the catalog link dropped"))]),
            catalog_profile(),
        );

        let error = connection
            .next()
            .await
            .expect_err("a broken catalog read is an error");
        assert!(
            format!("{error:#}").contains("the catalog link dropped"),
            "{error:#}"
        );
        assert_eq!(
            presenters.snapshot(),
            before,
            "a catalog failure stops no presenter and sets no stop flag"
        );
    }

    /// A clean close is latched: later reads return `Ok(None)` without polling
    /// the finished source again.
    #[tokio::test]
    async fn a_closed_catalog_latches_and_is_not_polled_again() {
        let mut connection = CatalogConnection::new(
            FakeCatalog::new(vec![Ok(V4Event::Closed)]),
            catalog_profile(),
        );

        assert_eq!(
            connection
                .next()
                .await
                .expect("a clean close is not an error"),
            None
        );
        assert_eq!(
            connection
                .next()
                .await
                .expect("a latched close is not an error"),
            None
        );
        assert_eq!(
            connection.source.polls, 1,
            "a finished source is not polled again"
        );
    }

    /// The default profile is only the handshake's decode declaration; it must
    /// still be one the host accepts as a hello.
    #[test]
    fn the_default_catalog_profile_is_a_valid_hello() {
        let profile = catalog_profile();
        assert_eq!(profile.codec_id, CODEC_ID_H264);
        assert!(profile.width > 0 && profile.height > 0);
        assert!(profile.initial_bitrate_kbps > 0);
        assert_eq!(profile.fps, 60);
    }

    /// The catalog connection must not advertise stereo: the host assigns the
    /// session mix to every profile that does, and this connection has no sink,
    /// so a stereo bit here is a second copy of the mix (and a duplicate
    /// playback in a multi-window run).
    #[test]
    fn the_catalog_profile_advertises_no_audio() {
        let profile = catalog_profile();
        assert_eq!(profile.audio_layouts, 0);
        assert!(
            !nesprotocol::v4::control::supports_audio_layout(profile.audio_layouts, 1),
            "stereo must not be advertised by the catalog connection"
        );
    }
}
