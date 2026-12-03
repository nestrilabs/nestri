//! The v4 client session: catalog, subscriptions, streams and feedback.
//!
//! See the [module docs](super) for the shape. This file is the state machine:
//! [`ClientSession::handle`] takes one control message or one media datagram
//! and returns the messages the transport should send and the media the
//! presentation should receive.

use std::collections::HashMap;
use std::fmt;

use nesprotocol::v4::WireError;
use nesprotocol::v4::clock::ClockProbe;
use nesprotocol::v4::control::{ClientProfile, ControlMessage, DecodedControl};
use nesprotocol::v4::ids::{StreamId, WindowId};
use nesprotocol::v4::media::{MediaKind, StreamDescriptor, decode_media_header};
use nesprotocol::v4::report::ReceiverReport;
use nesprotocol::v4::wire::decode_envelope;

use super::catalog::WindowCatalog;

/// Something the client could not accept.
///
/// The only refusal this layer owns is a wire refusal. A control kind this
/// build does not know is not an error (it is ignored), and a datagram for an
/// unassigned stream is not an error (it is counted). What is left is a known
/// message or a media datagram whose bytes do not decode.
#[derive(Debug, PartialEq, Eq)]
pub enum ClientError {
    /// A known control message or a media datagram did not decode.
    Wire(WireError),
}

impl fmt::Display for ClientError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Wire(error) => write!(out, "v4 wire: {error}"),
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Wire(error) => Some(error),
        }
    }
}

impl From<WireError> for ClientError {
    fn from(error: WireError) -> Self {
        Self::Wire(error)
    }
}

/// One thing the transport handed to the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientInput {
    /// One complete control envelope, exactly as it arrived on the reliable
    /// stream.
    ControlBytes(Vec<u8>),
    /// One complete media datagram, header included.
    MediaDatagram(Vec<u8>),
}

/// One thing the session wants sent or shown.
///
/// The control variants are messages for the host; `Frame` and `Audio` are for
/// the local decoder. No media bytes are ever wrapped in a control message:
/// media leaves here as payload, and control leaves as its own variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientOutput {
    /// Ask the host for a window at this profile.
    Subscribe {
        /// The selected window.
        window: WindowId,
        /// The negotiated profile. Never changes for the session.
        profile: ClientProfile,
    },
    /// Stop asking for a window.
    Unsubscribe {
        /// The window being dropped.
        window: WindowId,
    },
    /// Ask for a new bitrate target on a window's stream.
    ///
    /// Only the target moves; the profile does not.
    BitrateUpdate {
        /// The window whose stream changes.
        window: WindowId,
        /// The requested target in kbit/s.
        kbps: u32,
    },
    /// One video datagram's payload, routed to its window.
    ///
    /// `data` is the payload after the fixed media header and extension area.
    /// The header is consumed for routing and is not repeated here.
    Frame {
        /// The window the stream belongs to.
        window: WindowId,
        /// The stream the datagram named.
        stream: StreamId,
        /// The datagram payload.
        data: Vec<u8>,
    },
    /// One audio datagram's payload. Audio is one mix for the session and has
    /// no window.
    Audio {
        /// The audio stream the datagram named.
        stream: StreamId,
        /// The datagram payload.
        data: Vec<u8>,
    },
    /// A receiver report for the controller.
    ///
    /// This core does not schedule reports and makes no decision from one. The
    /// variant is the output shape the layer that produces reports uses; a
    /// report received from the host is kept and exposed through
    /// [`ClientSession::last_report`].
    Feedback(ReceiverReport),
    /// A clock probe for the transport.
    ///
    /// The core originates no probe and has no clock: a probe is emitted by the
    /// layer that owns the clock. A probe received from the host is kept and
    /// exposed through [`ClientSession::last_probe`], and its `client_recv_us`
    /// is left for that layer to fill in.
    ClockProbe(ClockProbe),
}

/// A window this client has selected.
///
/// The subscription exists from the moment the window opens; the stream stays
/// `None` until the host assigns one. That is what makes "wait for
/// `StreamAssigned`" explicit rather than inferred from a stream map entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    /// The selected window.
    pub window: WindowId,
    /// The profile sent with the subscribe and held for the session.
    pub profile: ClientProfile,
    /// The stream the host assigned, if it has.
    pub stream: Option<StreamId>,
    /// The last bitrate target this client asked for.
    pub requested_kbps: u32,
}

/// One assigned stream and what it has delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamState {
    /// The stream id media headers carry.
    pub stream: StreamId,
    /// The window a video stream shows. `None` for the session audio mix.
    pub window: Option<WindowId>,
    /// The descriptor the host assigned.
    pub descriptor: StreamDescriptor,
    /// Datagrams routed for this stream.
    pub datagrams: u64,
    /// Payload bytes routed for this stream.
    pub bytes: u64,
}

/// What the core has heard from the host that is not a route.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Feedback {
    last_report: Option<ReceiverReport>,
    last_probe: Option<ClockProbe>,
    last_error: Option<(u16, String)>,
}

/// The v4 client state machine.
///
/// It owns the catalog, the client's subscriptions, the assigned streams and
/// the last feedback it saw. It owns no socket, no decoder, no encoder and no
/// clock.
#[derive(Debug, Clone)]
pub struct ClientSession {
    profile: ClientProfile,
    catalog: WindowCatalog,
    subscriptions: HashMap<WindowId, Subscription>,
    streams: HashMap<StreamId, StreamState>,
    feedback: Feedback,
    ignored_media_datagrams: u64,
    ignored_stream_assignments: u64,
}

impl ClientSession {
    /// A session for one negotiated profile.
    ///
    /// The profile is fixed for the session: every subscribe carries this
    /// exact value, including `audio_layouts`, and no input changes it.
    pub fn new(profile: ClientProfile) -> Self {
        Self {
            profile,
            catalog: WindowCatalog::new(),
            subscriptions: HashMap::new(),
            streams: HashMap::new(),
            feedback: Feedback::default(),
            ignored_media_datagrams: 0,
            ignored_stream_assignments: 0,
        }
    }

    /// Handle one control message or one media datagram.
    ///
    /// # Errors
    ///
    /// A known control message or a media datagram whose bytes do not decode.
    /// An unknown control kind and a datagram for an unassigned stream are not
    /// errors; they leave state alone and are counted where counting applies.
    pub fn handle(&mut self, input: ClientInput) -> Result<Vec<ClientOutput>, ClientError> {
        match input {
            ClientInput::ControlBytes(bytes) => self.handle_control(&bytes),
            ClientInput::MediaDatagram(bytes) => self.handle_media(&bytes),
        }
    }

    fn handle_control(&mut self, bytes: &[u8]) -> Result<Vec<ClientOutput>, ClientError> {
        let envelope = decode_envelope(bytes)?;
        // The whole message decodes before any state changes, so a known
        // message with a malformed body leaves the session untouched.
        let message = match ControlMessage::decode(&envelope)? {
            DecodedControl::Message(message) => message,
            // The wire says an unknown message type is ignored unless it
            // answers a request this build made. This core makes no requests
            // that an unknown kind could answer, so there is nothing to fail
            // and nothing to change.
            DecodedControl::Unknown { .. } => return Ok(Vec::new()),
        };
        Ok(self.apply(message))
    }

    /// Apply one decoded control message and return what it asks the caller to
    /// send.
    ///
    /// Every branch is a state change with no failure path: the message has
    /// already decoded, and the session's invariants (a stream belongs to at
    /// most one window, an assignment only for a selected window) are enforced
    /// by ignoring the contradictory message and counting it.
    fn apply(&mut self, message: ControlMessage) -> Vec<ClientOutput> {
        let mut outputs = Vec::new();

        match message {
            ControlMessage::WindowOpened(info) => {
                let window = info.id;
                self.catalog.open(info);
                if self.subscriptions.contains_key(&window) {
                    // A repeated open is a retry, not a second selection.
                    return outputs;
                }
                let profile = self.profile.clone();
                self.subscriptions.insert(
                    window,
                    Subscription {
                        window,
                        profile: profile.clone(),
                        stream: None,
                        requested_kbps: profile.initial_bitrate_kbps,
                    },
                );
                outputs.push(ClientOutput::Subscribe { window, profile });
            }
            ControlMessage::WindowChanged(info) => {
                self.catalog.changed(info);
            }
            ControlMessage::WindowClosed(window) => {
                self.catalog.close(window);
                let was_subscribed = self.subscriptions.remove(&window).is_some();
                // Only video streams name a window; the session audio mix has
                // none and is not dropped by a window closing.
                self.streams.retain(|_, state| state.window != Some(window));
                if was_subscribed {
                    outputs.push(ClientOutput::Unsubscribe { window });
                }
            }
            ControlMessage::PrimaryChanged(primary) => {
                self.catalog.set_primary(primary);
            }
            ControlMessage::StreamAssigned {
                window,
                stream,
                descriptor,
            } => self.accept_assignment(window, stream, descriptor),
            ControlMessage::ReceiverReport(report) => {
                // A measurement, not a decision. Stored for the controller;
                // this core does not turn it into a bitrate by itself.
                self.feedback.last_report = Some(report);
            }
            ControlMessage::ClockProbe(probe) => {
                // The probe's four timestamps are observations. The transport
                // that owns the clock completes `client_recv_us`; the core
                // neither invents a timestamp nor schedules another probe.
                self.feedback.last_probe = Some(probe);
            }
            ControlMessage::Error { code, message } => {
                self.feedback.last_error = Some((code, message));
            }
            // These are the client's own outbound kinds, or a host
            // notification that changes no route. A host echoing a subscribe
            // back is not a subscription transition; a bitrate update is the
            // host's new target, and this core has nothing to retarget.
            ControlMessage::Hello { .. }
            | ControlMessage::Subscribe { .. }
            | ControlMessage::Unsubscribe { .. }
            | ControlMessage::BitrateUpdate { .. } => {}
        }

        outputs
    }

    /// Bind a host assignment to its subscription, or count it and ignore it.
    fn accept_assignment(
        &mut self,
        window: WindowId,
        stream: StreamId,
        descriptor: StreamDescriptor,
    ) {
        if !self.subscriptions.contains_key(&window) {
            self.ignored_stream_assignments += 1;
            return;
        }

        // A video stream belongs to a window; the session audio mix does not.
        let stream_window = match &descriptor {
            StreamDescriptor::Video(video) => Some(video.window),
            StreamDescriptor::Audio(_) => None,
        };

        // A stream id that already belongs elsewhere is contradictory. Keep
        // the existing route and count the assignment rather than silently
        // pointing the id at a second window.
        let (datagrams, bytes) = match self.streams.get(&stream) {
            Some(existing) if existing.window == stream_window => {
                (existing.datagrams, existing.bytes)
            }
            Some(_) => {
                self.ignored_stream_assignments += 1;
                return;
            }
            None => (0, 0),
        };

        if let Some(window) = stream_window
            && let Some(subscription) = self.subscriptions.get_mut(&window)
        {
            subscription.stream = Some(stream);
        }

        self.streams.insert(
            stream,
            StreamState {
                stream,
                window: stream_window,
                descriptor,
                datagrams,
                bytes,
            },
        );
    }

    fn handle_media(&mut self, bytes: &[u8]) -> Result<Vec<ClientOutput>, ClientError> {
        let (header, payload) = decode_media_header(bytes)?;
        let stream = header.stream_id;

        // The header's stream id is the route. A stream that was never
        // assigned — or was dropped by an unsubscribe — is counted, not an
        // error: a datagram can outlive the subscription that caused it.
        let Some(state) = self.streams.get(&stream) else {
            self.ignored_media_datagrams += 1;
            return Ok(Vec::new());
        };
        let kind_matches = matches!(
            (&state.descriptor, header.kind),
            (StreamDescriptor::Video(_), MediaKind::Video)
                | (StreamDescriptor::Audio(_), MediaKind::Audio)
        );
        let window = state.window;
        if !kind_matches {
            self.ignored_media_datagrams += 1;
            return Ok(Vec::new());
        }

        let data = payload.to_vec();
        let Some(state) = self.streams.get_mut(&stream) else {
            self.ignored_media_datagrams += 1;
            return Ok(Vec::new());
        };
        state.datagrams += 1;
        state.bytes += data.len() as u64;

        match header.kind {
            MediaKind::Video => match window {
                Some(window) => Ok(vec![ClientOutput::Frame {
                    window,
                    stream,
                    data,
                }]),
                // A video descriptor with no window would name no route; it
                // cannot be constructed by `accept_assignment`, and is counted
                // rather than unwrapped.
                None => {
                    self.ignored_media_datagrams += 1;
                    Ok(Vec::new())
                }
            },
            MediaKind::Audio => Ok(vec![ClientOutput::Audio { stream, data }]),
        }
    }

    /// Ask the host to change one subscribed window's bitrate target.
    ///
    /// An unsubscribed window has no stream to retarget, so the request is
    /// dropped rather than sent against nothing. The profile is untouched.
    pub fn request_bitrate(&mut self, window: WindowId, kbps: u32) -> Vec<ClientOutput> {
        let Some(subscription) = self.subscriptions.get_mut(&window) else {
            return Vec::new();
        };
        subscription.requested_kbps = kbps;
        vec![ClientOutput::BitrateUpdate { window, kbps }]
    }

    /// The negotiated profile this session subscribes with.
    pub fn profile(&self) -> &ClientProfile {
        &self.profile
    }

    /// The host's window catalog as this client last saw it.
    pub fn catalog(&self) -> &WindowCatalog {
        &self.catalog
    }

    /// This client's subscription for a window, if it selected one.
    pub fn subscription(&self, window: WindowId) -> Option<&Subscription> {
        self.subscriptions.get(&window)
    }

    /// An assigned stream's state, if the host assigned it.
    pub fn stream(&self, stream: StreamId) -> Option<&StreamState> {
        self.streams.get(&stream)
    }

    /// How many datagrams named a stream this client has not been assigned.
    pub fn ignored_media_datagrams(&self) -> u64 {
        self.ignored_media_datagrams
    }

    /// How many assignments named an unselected window or a conflicting stream.
    pub fn ignored_stream_assignments(&self) -> u64 {
        self.ignored_stream_assignments
    }

    /// The last receiver report the host sent, if any.
    pub fn last_report(&self) -> Option<&ReceiverReport> {
        self.feedback.last_report.as_ref()
    }

    /// The last clock probe the host sent, if any.
    pub fn last_probe(&self) -> Option<&ClockProbe> {
        self.feedback.last_probe.as_ref()
    }

    /// The last typed refusal the host sent, if any.
    pub fn last_error(&self) -> Option<(u16, &str)> {
        self.feedback
            .last_error
            .as_ref()
            .map(|(code, message)| (*code, message.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::control::{
        AUDIO_LAYOUT_STEREO, AUDIO_LAYOUT_SURROUND_51, CaptureSources, KIND_WINDOW_CLOSED,
        WindowInfo, WindowRole,
    };
    use nesprotocol::v4::fec::{FEC_SCHEME_RS, FecParams};
    use nesprotocol::v4::media::{
        FLAG_KEYFRAME, MEDIA_VERSION, MediaHeader, VideoStreamDescriptor, encode_media_header,
    };
    use nesprotocol::v4::wire::{Envelope, encode_envelope, put_tlv};

    fn profile() -> ClientProfile {
        ClientProfile {
            codec_id: 7,
            bit_depth: 10,
            chroma: 1,
            width: 1920,
            height: 1080,
            fps: 60,
            initial_bitrate_kbps: 20_000,
            audio_layouts: AUDIO_LAYOUT_STEREO | AUDIO_LAYOUT_SURROUND_51,
        }
    }

    fn window(id: WindowId) -> WindowInfo {
        WindowInfo {
            id,
            title: format!("window {id}"),
            app_id: Some("org.example.App".to_string()),
            role: WindowRole::Regular,
            width: 1920,
            height: 1080,
            focused: false,
            fullscreen: false,
            primary: false,
            sources: CaptureSources::COMPOSITOR,
            has_overlays: false,
        }
    }

    fn video_descriptor(window: WindowId, stream: StreamId) -> StreamDescriptor {
        StreamDescriptor::Video(VideoStreamDescriptor {
            stream_id: stream,
            window,
            session_id: 0x1122_3344_5566_7788,
            codec_id: 7,
            bit_depth: 10,
            chroma: 1,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 20_000,
            fec: FecParams {
                scheme_id: FEC_SCHEME_RS,
                data_packets: 16,
                repair_packets: 0,
                group: 0,
            },
        })
    }

    fn control_bytes(message: &ControlMessage) -> Vec<u8> {
        let envelope = message.encode().expect("message encodes");
        let mut bytes = Vec::new();
        encode_envelope(&mut bytes, &envelope).expect("envelope encodes");
        bytes
    }

    fn control(session: &mut ClientSession, message: ControlMessage) -> Vec<ClientOutput> {
        session
            .handle(ClientInput::ControlBytes(control_bytes(&message)))
            .expect("control message is accepted")
    }

    fn datagram(stream: StreamId, payload: &[u8]) -> Vec<u8> {
        let header = MediaHeader {
            version: MEDIA_VERSION,
            kind: MediaKind::Video,
            flags: FLAG_KEYFRAME,
            reserved: 0,
            stream_id: stream,
            frame_seq: 1,
            packet_index: 0,
            packet_count: 1,
            sent_us: 0,
            ext_len: 0,
        };
        let mut bytes = Vec::new();
        encode_media_header(&mut bytes, &header);
        bytes.extend_from_slice(payload);
        bytes
    }

    fn media(session: &mut ClientSession, bytes: Vec<u8>) -> Vec<ClientOutput> {
        session
            .handle(ClientInput::MediaDatagram(bytes))
            .expect("media datagram is accepted")
    }

    fn subscribe(session: &mut ClientSession, window_id: WindowId) -> ClientOutput {
        let outputs = control(session, ControlMessage::WindowOpened(window(window_id)));
        assert_eq!(outputs.len(), 1, "one subscribe per selected window");
        outputs.into_iter().next().expect("one output")
    }

    fn assign(session: &mut ClientSession, window: WindowId, stream: StreamId) {
        let outputs = control(
            session,
            ControlMessage::StreamAssigned {
                window,
                stream,
                descriptor: video_descriptor(window, stream),
            },
        );
        assert!(outputs.is_empty(), "an assignment alone emits nothing");
    }

    #[test]
    fn a_window_catalog_opens_and_closes_without_dropping_other_subscriptions() {
        let mut session = ClientSession::new(profile());

        assert_eq!(
            subscribe(&mut session, 1),
            ClientOutput::Subscribe {
                window: 1,
                profile: profile(),
            }
        );
        assert_eq!(
            subscribe(&mut session, 2),
            ClientOutput::Subscribe {
                window: 2,
                profile: profile(),
            }
        );

        assign(&mut session, 1, 9);
        assign(&mut session, 2, 10);

        assert_eq!(
            control(&mut session, ControlMessage::WindowClosed(1)),
            vec![ClientOutput::Unsubscribe { window: 1 }],
            "closing one window unsubscribes exactly that window"
        );

        assert!(!session.catalog().contains(1), "the closed window is gone");
        assert!(
            session.catalog().contains(2),
            "the other window is still open"
        );
        assert!(
            session.subscription(1).is_none(),
            "the closed window's subscription is gone"
        );
        assert!(
            session.subscription(2).is_some(),
            "the other subscription survived"
        );

        assert_eq!(
            media(&mut session, datagram(10, b"still streaming")),
            vec![ClientOutput::Frame {
                window: 2,
                stream: 10,
                data: b"still streaming".to_vec(),
            }],
            "the surviving subscription still routes its stream"
        );
        assert!(
            media(&mut session, datagram(9, b"closed")).is_empty(),
            "the closed window's stream is no longer routable"
        );
        assert!(
            control(&mut session, ControlMessage::WindowClosed(1)).is_empty(),
            "closing an already-closed window emits no second unsubscribe"
        );
    }

    #[test]
    fn a_subscribe_emits_the_negotiated_profile_and_waits_for_stream_assigned() {
        let mut session = ClientSession::new(profile());

        assert_eq!(
            subscribe(&mut session, 7),
            ClientOutput::Subscribe {
                window: 7,
                profile: profile(),
            },
            "the subscribe carries the negotiated profile, audio layouts included"
        );
        assert_eq!(
            session.subscription(7).map(|sub| sub.stream),
            Some(None),
            "the subscription waits for an assignment"
        );

        assert!(
            media(&mut session, datagram(9, b"too early")).is_empty(),
            "a datagram before the assignment is not routed"
        );
        assert_eq!(session.ignored_media_datagrams(), 1);

        assign(&mut session, 7, 9);
        assert_eq!(
            session.subscription(7).and_then(|sub| sub.stream),
            Some(9),
            "the assignment binds the stream to the subscription"
        );

        assert_eq!(
            media(&mut session, datagram(9, b"now")),
            vec![ClientOutput::Frame {
                window: 7,
                stream: 9,
                data: b"now".to_vec(),
            }]
        );

        assert!(
            control(&mut session, ControlMessage::WindowOpened(window(7))).is_empty(),
            "a repeated open does not subscribe twice"
        );
    }

    #[test]
    fn an_unknown_control_message_does_not_change_state() {
        let mut session = ClientSession::new(profile());
        subscribe(&mut session, 7);
        assign(&mut session, 7, 9);

        // A kind this build does not define, with a body whose tags it also
        // does not know. It must decode as unknown and change nothing.
        let mut body = Vec::new();
        put_tlv(&mut body, 0x0300, &[0xAA, 0xBB]);
        let envelope = Envelope {
            kind: 0x7E01,
            flags: 0,
            body,
        };
        let mut bytes = Vec::new();
        encode_envelope(&mut bytes, &envelope).expect("unknown envelope encodes");

        assert_eq!(
            session
                .handle(ClientInput::ControlBytes(bytes))
                .expect("an unknown kind is ignored, not refused"),
            Vec::<ClientOutput>::new()
        );
        assert!(session.catalog().contains(7), "the catalog is unchanged");
        assert_eq!(
            session.subscription(7).and_then(|sub| sub.stream),
            Some(9),
            "the subscription is unchanged"
        );

        assert_eq!(
            media(&mut session, datagram(9, b"after")),
            vec![ClientOutput::Frame {
                window: 7,
                stream: 9,
                data: b"after".to_vec(),
            }],
            "routing still works after an unknown message"
        );

        // A known kind with a malformed body is a different case: it is an
        // error, and the failed message must not have changed state either.
        let malformed = Envelope {
            kind: KIND_WINDOW_CLOSED,
            flags: 0,
            body: Vec::new(),
        };
        let mut bytes = Vec::new();
        encode_envelope(&mut bytes, &malformed).expect("empty body is a TLV list");
        assert_eq!(
            session.handle(ClientInput::ControlBytes(bytes)),
            Err(ClientError::Wire(WireError::MissingControlField {
                field: "window"
            }))
        );
        assert!(session.catalog().contains(7));
        assert!(session.subscription(7).is_some());
        assert_eq!(
            media(&mut session, datagram(9, b"still")),
            vec![ClientOutput::Frame {
                window: 7,
                stream: 9,
                data: b"still".to_vec(),
            }]
        );
    }

    #[test]
    fn a_media_datagram_is_routed_to_its_window_stream() {
        let mut session = ClientSession::new(profile());
        subscribe(&mut session, 1);
        subscribe(&mut session, 2);
        assign(&mut session, 1, 9);
        assign(&mut session, 2, 10);

        assert_eq!(
            media(&mut session, datagram(10, b"window two")),
            vec![ClientOutput::Frame {
                window: 2,
                stream: 10,
                data: b"window two".to_vec(),
            }],
            "the header's stream id selects the window"
        );

        assert!(
            media(&mut session, datagram(42, b"nobody's stream")).is_empty(),
            "an unassigned stream is ignored"
        );
        assert_eq!(
            session.ignored_media_datagrams(),
            1,
            "the ignored datagram is counted"
        );

        assert_eq!(
            session.stream(10).map(|state| state.datagrams),
            Some(1),
            "the routed stream counts what it delivered"
        );

        // A malformed media header is refused, unlike an unknown stream id.
        assert!(matches!(
            session.handle(ClientInput::MediaDatagram(vec![0; 4])),
            Err(ClientError::Wire(WireError::TruncatedMediaHeader { .. }))
        ));
    }

    #[test]
    fn an_assignment_for_an_unselected_window_is_ignored() {
        let mut session = ClientSession::new(profile());

        let outputs = control(
            &mut session,
            ControlMessage::StreamAssigned {
                window: 7,
                stream: 9,
                descriptor: video_descriptor(7, 9),
            },
        );
        assert!(outputs.is_empty());
        assert_eq!(
            session.ignored_stream_assignments(),
            1,
            "only a subscribed window can be assigned a stream"
        );
        assert!(session.stream(9).is_none());
        assert!(media(&mut session, datagram(9, b"unroutable")).is_empty());
    }

    #[test]
    fn a_bitrate_request_names_only_a_subscribed_window() {
        let mut session = ClientSession::new(profile());
        subscribe(&mut session, 7);
        assign(&mut session, 7, 9);

        assert_eq!(
            session.request_bitrate(7, 8_000),
            vec![ClientOutput::BitrateUpdate {
                window: 7,
                kbps: 8_000
            }]
        );
        assert_eq!(
            session.subscription(7).map(|sub| sub.requested_kbps),
            Some(8_000),
            "the request is remembered on that subscription"
        );
        assert!(
            session.request_bitrate(8, 4_000).is_empty(),
            "an unsubscribed window has no target to change"
        );
        assert!(
            session.subscription(7).is_some(),
            "another window's request changes nothing"
        );
    }

    #[test]
    fn an_audio_stream_is_routed_to_audio_not_to_a_window() {
        let mut session = ClientSession::new(profile());
        subscribe(&mut session, 7);

        let audio = StreamDescriptor::Audio(nesprotocol::v4::audio::AudioStreamDescriptor {
            stream_id: 11,
            codec_id: nesprotocol::v4::audio::CODEC_OPUS,
            sample_rate: 48_000,
            channels: 2,
            layout: nesprotocol::v4::audio::ChannelLayout::Stereo,
            frame_duration_us: 20_000,
            config: vec![0x01, 0x00, 0x02],
            fec: vec![0x01, 0x0A],
        });
        assert!(
            control(
                &mut session,
                ControlMessage::StreamAssigned {
                    window: 7,
                    stream: 11,
                    descriptor: audio,
                }
            )
            .is_empty()
        );

        let header = MediaHeader {
            version: MEDIA_VERSION,
            kind: MediaKind::Audio,
            flags: 0,
            reserved: 0,
            stream_id: 11,
            frame_seq: 1,
            packet_index: 0,
            packet_count: 1,
            sent_us: 0,
            ext_len: 0,
        };
        let mut bytes = Vec::new();
        encode_media_header(&mut bytes, &header);
        bytes.extend_from_slice(b"opus");

        assert_eq!(
            media(&mut session, bytes),
            vec![ClientOutput::Audio {
                stream: 11,
                data: b"opus".to_vec(),
            }],
            "audio has no window and is never routed as video"
        );
    }

    #[test]
    fn a_catalog_change_updates_metadata_without_resubscribing() {
        let mut session = ClientSession::new(profile());
        subscribe(&mut session, 7);

        let mut renamed = window(7);
        renamed.title = "renamed".to_string();
        renamed.width = 1280;
        assert!(
            control(&mut session, ControlMessage::WindowChanged(renamed)).is_empty(),
            "a metadata change is not a new subscription"
        );

        let info = session.catalog().get(7).expect("the window is still open");
        assert_eq!(info.title, "renamed");
        assert_eq!(info.width, 1280);
        assert_eq!(session.catalog().len(), 1);
        assert_eq!(
            session.subscription(7).map(|sub| sub.stream),
            Some(None),
            "the subscription is unchanged"
        );

        assert!(
            control(&mut session, ControlMessage::PrimaryChanged(Some(7))).is_empty(),
            "a primary hint is not a subscription transition"
        );
        assert_eq!(session.catalog().primary(), Some(7));
        assert!(
            session
                .catalog()
                .get(7)
                .expect("the window is still open")
                .primary
        );

        assert!(
            control(&mut session, ControlMessage::WindowChanged(window(99))).is_empty(),
            "a change for a window that never opened is ignored"
        );
        assert!(!session.catalog().contains(99));
    }

    #[test]
    fn a_stream_cannot_be_assigned_to_a_second_window() {
        let mut session = ClientSession::new(profile());
        subscribe(&mut session, 1);
        subscribe(&mut session, 2);
        assign(&mut session, 1, 9);

        assert!(
            control(
                &mut session,
                ControlMessage::StreamAssigned {
                    window: 2,
                    stream: 9,
                    descriptor: video_descriptor(2, 9),
                }
            )
            .is_empty()
        );
        assert_eq!(
            session.ignored_stream_assignments(),
            1,
            "a stream id keeps its first route"
        );
        assert_eq!(
            session.stream(9).and_then(|state| state.window),
            Some(1),
            "the first window still owns the stream"
        );
        assert_eq!(
            media(&mut session, datagram(9, b"first route")),
            vec![ClientOutput::Frame {
                window: 1,
                stream: 9,
                data: b"first route".to_vec(),
            }]
        );
    }
}
