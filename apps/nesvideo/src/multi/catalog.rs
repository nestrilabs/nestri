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
//! close is `Ok(None)`; a failed read stays an `Err` so the app can tell a
//! host that left from a connection that broke.

use anyhow::Context;
use nesclient::NestriTicket;
use nesclient::v4::{V4Client, V4Event};
use nesprotocol::v4::codec::CODEC_ID_H264;
use nesprotocol::v4::control::{ClientProfile, ControlMessage, WindowInfo};
use nesprotocol::v4::ids::WindowId;

use crate::v4::{V4_DEFAULT_BITRATE_KBPS, profile_parts};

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
pub fn catalog_profile() -> ClientProfile {
    profile_parts(
        CODEC_ID_H264,
        CATALOG_WIDTH,
        CATALOG_HEIGHT,
        V4_DEFAULT_BITRATE_KBPS,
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
    /// The connection ended cleanly.
    End,
}

/// Decode one transport event for a catalog reader.
///
/// Exhaustive on purpose: a new `V4Event` variant has to be classified here
/// rather than silently falling into "ignore".
fn read_event(event: V4Event) -> CatalogRead {
    match event {
        V4Event::Catalog(message) => match catalog_update(message) {
            Some(update) => CatalogRead::Update(update),
            None => CatalogRead::Ignore,
        },
        V4Event::Frame { .. } | V4Event::Audio { .. } => CatalogRead::Ignore,
        V4Event::Closed => CatalogRead::End,
    }
}

/// One long-lived v4 connection that follows the host's catalog.
pub struct CatalogConnection {
    client: V4Client,
    profile: ClientProfile,
}

impl CatalogConnection {
    /// Dial the host and say hello with `profile`.
    ///
    /// The profile is required by the handshake, not by the catalog read; its
    /// picture need not match any presented window. No window is selected, so
    /// the host replays its catalog and then keeps the connection for later
    /// window open, change, close and primary messages.
    pub async fn open(ticket: &NestriTicket, profile: ClientProfile) -> anyhow::Result<Self> {
        let client = V4Client::connect(ticket, profile.clone())
            .await
            .context("could not open the v4 catalog connection")?;
        Ok(Self { client, profile })
    }

    /// The profile this connection greeted the host with, for a reconnect.
    pub fn profile(&self) -> &ClientProfile {
        &self.profile
    }

    /// Read the next catalog change.
    ///
    /// Media is ignored: a catalog connection has no subscription, so a frame
    /// or audio datagram is not for it. `Ok(None)` means the connection ended
    /// cleanly; an `Err` is a broken read. Either one leaves every presenter
    /// exactly as it was: this type owns no presenter, no stop flag and no
    /// window.
    pub async fn next(&mut self) -> anyhow::Result<Option<CatalogUpdate>> {
        loop {
            match read_event(self.client.next().await?) {
                CatalogRead::Update(update) => return Ok(Some(update)),
                CatalogRead::Ignore => continue,
                CatalogRead::End => return Ok(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesclient::v4::{ClientInput, ClientOutput, ClientSession};
    use nesprotocol::v4::codec::CODEC_ID_H264;
    use nesprotocol::v4::control::{CaptureSources, WindowRole};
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
        assert_eq!(read_event(frame), CatalogRead::Ignore);
        assert_eq!(
            read_event(V4Event::Catalog(ControlMessage::Error {
                code: 1,
                message: "not a catalog change".to_owned(),
            })),
            CatalogRead::Ignore
        );
        assert_eq!(read_event(V4Event::Closed), CatalogRead::End);
        assert_eq!(
            read_event(V4Event::Catalog(ControlMessage::WindowOpened(window(
                7, true
            )))),
            CatalogRead::Update(CatalogUpdate::Opened(window(7, true)))
        );
    }

    /// A failed read is returned to its caller. This module owns no presenter,
    /// no stop flag and no window, so a catalog loss has nothing here that
    /// could stop an existing presenter.
    #[test]
    fn a_catalog_failure_does_not_stop_existing_presenters() {
        let source = production_code();
        for forbidden in ["Presenter", "AtomicBool", ".stop(", ".drain(", ".remove("] {
            assert!(
                !source.contains(forbidden),
                "the catalog connection must not contain `{forbidden}`"
            );
        }

        assert_eq!(
            read_event(V4Event::Closed),
            CatalogRead::End,
            "a clean close is a value the caller can report"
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
}
