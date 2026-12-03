//! The v4 host: one synthetic window on one ALPN.
//!
//! Plan 2A is a single window over a single connection: the implicit layer
//! captures one Vulkan surface, `neshub` advertises it as
//! [`super::capture::SYNTHETIC_WINDOW`], and one client reaches it over
//! [`ALPN_V4`]. This module is the seam between that connection and
//! [`nessession::HostSession`].
//!
//! It deliberately owns no transport policy beyond framing. [`V4Host::handle`]
//! turns one event into control envelopes and media datagrams; [`V4Server`]
//! moves those bytes onto one iroh connection. That split is what makes the
//! host testable without a socket: every decision is an input record and its
//! outputs are bytes.
//!
//! The slot rule is the important one. A captured frame and the bytes it was
//! encoded into arrive together as [`V4Event::Frame`]; both the publish into
//! the window's [`EncodedSlot`] and the [`HostInput::Frame`] happen in one
//! call, with no await between them. There is therefore no window in which a
//! newer publish can be packetised under an older capture event's timestamp.

use bytes::Bytes;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use nesprotocol::v4::control::{
    CaptureSources, DecodedControl, WindowInfo, WindowRole, decode_control_message,
    encode_control_message,
};
use nesprotocol::v4::ids::{ClientId, WindowId};
use nesprotocol::v4::wire::{
    ENVELOPE_HEADER_LEN, MAX_CONTROL_BODY, decode_envelope, encode_envelope,
};
use nessession::{CapturedFrame, EncodedFrame, HostInput, HostOutput, HostSession};
use tokio::sync::mpsc;

use super::encoded::{EncodedSlot, PreEncodedFactory};

/// The one ALPN a Plan 2A connection speaks.
///
/// Declared once in `nesprotocol::v4` so the client and host cannot drift, and
/// re-exported here for the host binary.
pub use nesprotocol::v4::ALPN_V4;

/// The one connection Plan 2A serves.
///
/// `ClientId` is the host's own name for a client; iroh names connections by
/// endpoint id. With one client there is nothing to disambiguate, and a stable
/// non-zero id keeps the session layer's statements about clients true.
pub const V4_CLIENT: ClientId = 1;

/// What the synthetic window claims about itself.
///
/// The layer IPC has no window identity, so the host advertises the one surface
/// it captures under [`super::capture::SYNTHETIC_WINDOW`]. The size and rate
/// are the values the capture was configured with, not measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V4HostConfig {
    /// The synthetic window's id.
    pub window: WindowId,
    /// Its logical width in pixels.
    pub width: u32,
    /// Its logical height in pixels.
    pub height: u32,
    /// The frame rate capture is configured to produce.
    pub fps: u16,
}

impl V4HostConfig {
    fn window_info(self) -> WindowInfo {
        WindowInfo {
            id: self.window,
            title: "Layer capture".to_owned(),
            app_id: None,
            role: WindowRole::Regular,
            width: self.width,
            height: self.height,
            focused: true,
            fullscreen: false,
            primary: true,
            // Plan 2A is the implicit-layer path. The compositor is not
            // consulted, so claiming a compositor buffer would be a lie.
            sources: CaptureSources::LAYER,
            has_overlays: false,
        }
    }
}

/// One input to the v4 host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum V4Event {
    /// Envelope bytes from a client's reliable control stream.
    Control {
        /// Who sent them.
        client: ClientId,
        /// One complete envelope, without the stream's length prefix.
        bytes: Vec<u8>,
    },
    /// One capture event and the frame it was already encoded into.
    ///
    /// Both halves travel together so the slot publish and the session's frame
    /// handling can happen without an await between them. The capture loop that
    /// constructs this lands in the next task; until then only the tests do.
    #[cfg_attr(not(test), allow(dead_code))]
    Frame {
        /// What capture produced.
        captured: CapturedFrame,
        /// What the layer encoded for it.
        encoded: EncodedFrame,
    },
    /// One client's connection is gone.
    ClientGone(ClientId),
}

/// One output from the v4 host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum V4Output {
    /// One control envelope for a client.
    Control {
        /// Who should receive it.
        client: ClientId,
        /// One complete envelope, without the stream's length prefix.
        bytes: Vec<u8>,
    },
    /// One complete media datagram for a client.
    Video {
        /// Who should receive it.
        client: ClientId,
        /// The datagram, header included.
        datagram: Vec<u8>,
    },
}

/// The host side of one v4 session: a catalog, sessions and the slot they read.
pub struct V4Host {
    host: HostSession,
    config: V4HostConfig,
    slot: EncodedSlot,
}

impl V4Host {
    /// A host offering one synthetic window.
    ///
    /// # Panics
    ///
    /// When `factory` does not capture `config.window`, or when the config
    /// names no window, picture or frame rate. Those are construction bugs:
    /// there would be no slot to publish into, or a catalog entry describing a
    /// window that cannot exist, and both would look like a capture gap later.
    pub fn new(factory: PreEncodedFactory, config: V4HostConfig) -> Self {
        assert_ne!(config.window, 0, "window id 0 names no window");
        assert!(
            config.width > 0 && config.height > 0 && config.fps > 0,
            "the synthetic window must name a picture and a frame rate"
        );
        let slot = factory.slot(config.window).unwrap_or_else(|| {
            panic!(
                "the factory does not capture window {}; the host would advertise a window it cannot publish",
                config.window
            )
        });
        let mut host = HostSession::new(factory);
        // No client is connected yet, so this addresses nobody. The catalog is
        // replayed from `on_hello` when one arrives.
        let _ = host.window_opened(config.window_info());
        tracing::info!(
            window = config.window,
            width = config.width,
            height = config.height,
            fps = config.fps,
            "advertising the synthetic layer-capture window"
        );
        Self { host, config, slot }
    }

    /// Apply one event and return the bytes it produced.
    pub fn handle(&mut self, event: V4Event) -> Vec<V4Output> {
        match event {
            V4Event::Control { client, bytes } => self.on_control(client, &bytes),
            V4Event::Frame { captured, encoded } => self.on_frame(captured, encoded),
            V4Event::ClientGone(client) => self
                .host
                .handle(HostInput::ClientGone(client))
                .into_iter()
                .filter_map(encode_output)
                .collect(),
        }
    }

    /// One client's control envelope.
    ///
    /// Everything that is not a message this build knows is ignored, as the
    /// wire requires: an unknown kind, a body that does not decode, or enough
    /// bytes to fail the envelope's own bounds. None of them is a reason to
    /// drop a connection, and there is no request here to answer with a typed
    /// error.
    fn on_control(&mut self, client: ClientId, bytes: &[u8]) -> Vec<V4Output> {
        let envelope = match decode_envelope(bytes) {
            Ok(envelope) => envelope,
            Err(error) => {
                tracing::debug!(%client, "ignoring a control frame that is not an envelope: {error}");
                return Vec::new();
            }
        };
        let decoded = match decode_control_message(&envelope) {
            Ok(decoded) => decoded,
            Err(error) => {
                tracing::debug!(
                    %client,
                    kind = format_args!("{:#06x}", envelope.kind),
                    "ignoring a control message this build cannot read: {error}"
                );
                return Vec::new();
            }
        };
        let DecodedControl::Message(message) = decoded else {
            // An unknown kind is not an error. The wire's rule is to ignore it
            // unless it answers a request this side made; with one synthetic
            // window and no outstanding request, there is nothing to answer.
            tracing::debug!(
                %client,
                kind = format_args!("{:#06x}", envelope.kind),
                "ignoring an unknown control kind"
            );
            return Vec::new();
        };
        self.host
            .handle(HostInput::Control { client, message })
            .into_iter()
            .filter_map(encode_output)
            .collect()
    }

    /// One capture event and the bytes it was encoded into.
    ///
    /// The publish and the session's frame call are deliberately adjacent and
    /// synchronous: an await between them would let the capture loop publish a
    /// newer frame into the same slot and the session would packetise it under
    /// this event's timestamp.
    fn on_frame(&mut self, captured: CapturedFrame, encoded: EncodedFrame) -> Vec<V4Output> {
        if captured.window != self.config.window {
            tracing::warn!(
                window = captured.window,
                expected = self.config.window,
                "ignoring a frame for a window this host does not advertise"
            );
            return Vec::new();
        }
        self.slot.publish(captured.seq, encoded);
        self.host
            .handle(HostInput::Frame(captured))
            .into_iter()
            .filter_map(encode_output)
            .collect()
    }
}

/// Turn one session output into the bytes the connection carries.
///
/// Control goes through the envelope encoder; video is already a complete
/// datagram. A control message that cannot be encoded is a host bug and is
/// dropped with a log rather than sent half-built. Audio has no v4 output in
/// Plan 2A and is reported, never relabelled as video.
fn encode_output(output: HostOutput) -> Option<V4Output> {
    match output {
        HostOutput::Control { client, message } => {
            let envelope = match encode_control_message(&message) {
                Ok(envelope) => envelope,
                Err(error) => {
                    tracing::error!(%client, "dropping a control message that will not encode: {error}");
                    return None;
                }
            };
            let mut bytes = Vec::new();
            if let Err(error) = encode_envelope(&mut bytes, &envelope) {
                tracing::error!(%client, "dropping a control message that will not frame: {error}");
                return None;
            }
            Some(V4Output::Control { client, bytes })
        }
        HostOutput::Video { client, datagram } => Some(V4Output::Video { client, datagram }),
        HostOutput::Audio { client, .. } => {
            tracing::error!(%client, "dropping audio: Plan 2A carries video only");
            None
        }
    }
}

/// One control stream frame: `[length u32 LE][envelope]`.
///
/// The envelope's own header also carries a body length, so this prefix is
/// framing for the stream reader rather than for the message. It lets a reader
/// take a whole message with one length check instead of trusting a header
/// before it has read the body.
async fn write_control(send: &mut SendStream, bytes: &[u8]) -> anyhow::Result<()> {
    let len = u32::try_from(bytes.len()).map_err(|_| {
        anyhow::anyhow!("control frame of {} bytes does not fit a u32", bytes.len())
    })?;
    send.write_all(&len.to_le_bytes()).await?;
    send.write_all(bytes).await?;
    Ok(())
}

/// Read one `[length u32 LE][envelope]` frame.
///
/// Bounded before allocating: a peer must not be able to name a 4 GiB frame and
/// make the host allocate it. The bound is the wire's own ceiling plus the
/// envelope header the body length excludes.
async fn read_control(recv: &mut RecvStream) -> anyhow::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > MAX_CONTROL_BODY + ENVELOPE_HEADER_LEN {
        anyhow::bail!("control frame of {len} bytes is outside the wire limit");
    }
    let mut bytes = vec![0u8; len];
    recv.read_exact(&mut bytes).await?;
    Ok(bytes)
}

/// Write every output to the connection. `false` means the control stream is
/// gone and the session should end.
async fn write_outputs(
    connection: &Connection,
    send: &mut SendStream,
    outputs: Vec<V4Output>,
) -> bool {
    for output in outputs {
        match output {
            V4Output::Control { bytes, .. } => {
                if let Err(error) = write_control(send, &bytes).await {
                    tracing::debug!("v4 control stream write failed: {error}");
                    return false;
                }
            }
            V4Output::Video { datagram, .. } => {
                // A datagram that will not fit is a packetisation bug (Task 4
                // bounds the payload). Dropping it is better than tearing down
                // the control stream the client is negotiating on.
                if let Err(error) = connection.send_datagram(Bytes::from(datagram)) {
                    tracing::warn!("dropping a v4 media datagram: {error}");
                }
            }
        }
    }
    true
}

/// The v4 host endpoint: one connection, one control stream and its datagrams.
pub struct V4Server {
    endpoint: iroh::Endpoint,
    host: V4Host,
    events: mpsc::Receiver<V4Event>,
}

impl V4Server {
    /// A server for `endpoint`, feeding `events` into `host`.
    pub fn new(endpoint: iroh::Endpoint, host: V4Host, events: mpsc::Receiver<V4Event>) -> Self {
        Self {
            endpoint,
            host,
            events,
        }
    }

    /// Accept one client and serve it until its connection ends.
    ///
    /// The client opens the control stream and writes its `Hello` on it; the
    /// host accepts that stream. A bidi stream is not visible to the peer until
    /// its first byte arrives, so a host-opened stream would leave the client's
    /// `accept_bi` waiting for a message the host is waiting for the client to
    /// send. Reads run on their own task because a frame read is several awaits
    /// and a cancellation halfway through would lose the stream's framing for
    /// every later message.
    pub async fn run(self) -> anyhow::Result<()> {
        let Self {
            endpoint,
            mut host,
            mut events,
        } = self;

        let Some(incoming) = endpoint.accept().await else {
            return Ok(());
        };
        let connection = incoming.await?;
        if connection.alpn() != ALPN_V4 {
            connection.close(0u32.into(), b"unexpected alpn");
            anyhow::bail!(
                "accepted a connection with ALPN {:?}, expected {ALPN_V4:?}",
                connection.alpn()
            );
        }
        let remote = connection.remote_id();
        tracing::info!(remote = %remote.fmt_short(), "v4 client connected");

        let (mut send, mut recv) = connection.accept_bi().await?;
        let (control_tx, mut control_rx) = mpsc::channel::<Vec<u8>>(64);
        let reader = tokio::spawn(async move {
            loop {
                match read_control(&mut recv).await {
                    Ok(bytes) => {
                        if control_tx.send(bytes).await.is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        tracing::debug!("v4 control stream ended: {error}");
                        break;
                    }
                }
            }
        });

        let client = V4_CLIENT;
        loop {
            tokio::select! {
                event = events.recv() => {
                    let Some(event) = event else {
                        // The capture side is gone; no new media can arrive.
                        break;
                    };
                    let outputs = host.handle(event);
                    if !write_outputs(&connection, &mut send, outputs).await {
                        break;
                    }
                }
                Some(bytes) = control_rx.recv() => {
                    let outputs = host.handle(V4Event::Control { client, bytes });
                    if !write_outputs(&connection, &mut send, outputs).await {
                        break;
                    }
                }
                _ = connection.closed() => break,
            }
        }

        reader.abort();
        let _ = host.handle(V4Event::ClientGone(client));
        let _ = send.finish();
        tracing::info!(remote = %remote.fmt_short(), "v4 client gone");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use nesprotocol::v4::codec::CODEC_ID_H264;
    use nesprotocol::v4::control::{AUDIO_LAYOUT_STEREO, ClientProfile, ControlMessage};
    use nesprotocol::v4::ids::WIRE_VERSION;
    use nesprotocol::v4::media::{MediaKind, StreamDescriptor, decode_media_datagram};
    use nesprotocol::v4::wire::Envelope;
    use nessession::EncodeError;

    /// A window id that exists only in these tests.
    const WINDOW: WindowId = 1;
    const CLIENT: ClientId = V4_CLIENT;
    const SEQ: u32 = 9;

    /// One call the host made on the layer's command sink.
    #[derive(Debug, PartialEq, Eq)]
    enum Command {
        Keyframe,
        Bitrate(u32),
    }

    #[derive(Default)]
    struct RecordingCommands {
        seen: Arc<Mutex<Vec<Command>>>,
    }

    impl RecordingCommands {
        fn new() -> (Self, Arc<Mutex<Vec<Command>>>) {
            let seen = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    seen: Arc::clone(&seen),
                },
                seen,
            )
        }
    }

    impl super::super::encoded::CaptureCommands for RecordingCommands {
        fn request_keyframe(&self) -> Result<(), EncodeError> {
            self.seen
                .lock()
                .expect("unpoisoned")
                .push(Command::Keyframe);
            Ok(())
        }

        fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError> {
            self.seen
                .lock()
                .expect("unpoisoned")
                .push(Command::Bitrate(kbps));
            Ok(())
        }
    }

    fn config() -> V4HostConfig {
        V4HostConfig {
            window: WINDOW,
            width: 1920,
            height: 1080,
            fps: 60,
        }
    }

    fn host() -> (V4Host, Arc<Mutex<Vec<Command>>>) {
        let (commands, seen) = RecordingCommands::new();
        let factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, commands);
        (V4Host::new(factory, config()), seen)
    }

    fn profile() -> ClientProfile {
        ClientProfile {
            codec_id: CODEC_ID_H264,
            bit_depth: 8,
            chroma: 0,
            width: 1920,
            height: 1080,
            fps: 60,
            initial_bitrate_kbps: 8_000,
            audio_layouts: AUDIO_LAYOUT_STEREO,
        }
    }

    fn hello() -> ControlMessage {
        ControlMessage::Hello {
            version: WIRE_VERSION,
            features: 0,
            profile: profile(),
        }
    }

    fn subscribe() -> ControlMessage {
        ControlMessage::Subscribe {
            window: WINDOW,
            profile: profile(),
        }
    }

    fn envelope(message: &ControlMessage) -> Vec<u8> {
        let envelope = encode_control_message(message).expect("control message encodes");
        let mut bytes = Vec::new();
        encode_envelope(&mut bytes, &envelope).expect("envelope encodes");
        bytes
    }

    fn decode(bytes: &[u8]) -> ControlMessage {
        let envelope = decode_envelope(bytes).expect("a well-formed envelope");
        match decode_control_message(&envelope).expect("a known control message") {
            DecodedControl::Message(message) => message,
            DecodedControl::Unknown { kind, .. } => {
                panic!("control kind {kind:#06x} is not one this build names")
            }
        }
    }

    fn control(bytes: Vec<u8>) -> V4Event {
        V4Event::Control {
            client: CLIENT,
            bytes,
        }
    }

    fn captured(seq: u32) -> CapturedFrame {
        CapturedFrame {
            window: WINDOW,
            seq,
            width: 1920,
            height: 1080,
            sent_us: 1_000_000 + u64::from(seq),
            // Capture already encoded the picture; the payload is the slot's.
            bytes: Vec::new(),
        }
    }

    fn encoded(keyframe: bool) -> EncodedFrame {
        EncodedFrame {
            data: vec![b"packet zero".to_vec(), b"packet one".to_vec()],
            keyframe,
        }
    }

    #[test]
    fn the_synthetic_window_is_advertised_after_hello() {
        let (mut host, _seen) = host();

        let outputs = host.handle(control(envelope(&hello())));

        let opened: Vec<WindowInfo> = outputs
            .iter()
            .filter_map(|output| match output {
                V4Output::Control { bytes, .. } => match decode(bytes) {
                    ControlMessage::WindowOpened(info) => Some(info),
                    _ => None,
                },
                V4Output::Video { .. } => None,
            })
            .collect();
        assert_eq!(opened.len(), 1, "one catalog entry for the one window");
        let info = &opened[0];
        assert_eq!(info.id, WINDOW);
        assert_eq!(info.width, 1920);
        assert_eq!(info.height, 1080);
        assert!(info.primary, "the only window is the primary candidate");
        assert_eq!(
            info.sources,
            CaptureSources::LAYER,
            "2A advertises the implicit-layer source it actually captures"
        );
        assert!(
            !info.sources.contains(CaptureSources::COMPOSITOR),
            "no compositor buffer exists in this slice"
        );
        assert!(
            outputs
                .iter()
                .all(|output| matches!(output, V4Output::Control { .. })),
            "a handshake produces control bytes only"
        );
    }

    #[test]
    fn subscribe_returns_one_stream_assigned_for_window_one() {
        let (mut host, _seen) = host();
        host.handle(control(envelope(&hello())));

        let outputs = host.handle(control(envelope(&subscribe())));

        assert_eq!(outputs.len(), 1, "a subscription is answered once");
        let V4Output::Control { client, bytes } = &outputs[0] else {
            panic!("a subscription must not produce media");
        };
        assert_eq!(*client, CLIENT);
        let ControlMessage::StreamAssigned {
            window,
            stream,
            descriptor,
        } = decode(bytes)
        else {
            panic!("a subscription is answered with a stream assignment");
        };
        assert_eq!(window, WINDOW);
        assert_ne!(stream, 0, "stream id zero names no stream");
        let StreamDescriptor::Video(video) = descriptor else {
            panic!("a window subscription is assigned a video stream");
        };
        assert_eq!(video.stream_id, stream);
        assert_eq!(video.window, WINDOW);
        assert_eq!(video.width, 1920);
        assert_eq!(video.height, 1080);
        assert_eq!(video.fps, 60, "the advertised window rate is the profile's");
        assert_eq!(video.codec_id, CODEC_ID_H264);
    }

    #[test]
    fn an_unknown_control_kind_is_ignored() {
        let (mut host, _seen) = host();
        // 0x01FE is inside the control-message block and is not a message this
        // build defines. An empty body is a valid TLV list, so only the kind is
        // unknown.
        let mut bytes = Vec::new();
        encode_envelope(
            &mut bytes,
            &Envelope {
                kind: 0x01FE,
                flags: 0,
                body: Vec::new(),
            },
        )
        .expect("an unknown kind still encodes");

        let outputs = host.handle(control(bytes));

        assert!(
            outputs.is_empty(),
            "an unknown control kind changes nothing and answers nothing"
        );
        // The host is still usable: an unknown message did not poison the
        // connection or its state.
        let outputs = host.handle(control(envelope(&hello())));
        assert!(
            outputs.iter().any(|output| matches!(
                output,
                V4Output::Control { bytes, .. }
                    if matches!(decode(bytes), ControlMessage::WindowOpened(_))
            )),
            "the handshake after an unknown message still answers"
        );
    }

    #[test]
    fn a_video_output_is_a_media_datagram_not_a_control_envelope() {
        let (mut host, _seen) = host();
        host.handle(control(envelope(&hello())));
        let assigned = host.handle(control(envelope(&subscribe())));
        let stream = assigned
            .iter()
            .find_map(|output| match output {
                V4Output::Control { bytes, .. } => match decode(bytes) {
                    ControlMessage::StreamAssigned { stream, .. } => Some(stream),
                    _ => None,
                },
                V4Output::Video { .. } => None,
            })
            .expect("the subscription was assigned a stream");
        let frame = encoded(true);

        let outputs = host.handle(V4Event::Frame {
            captured: captured(SEQ),
            encoded: frame.clone(),
        });

        assert_eq!(
            outputs.len(),
            frame.data.len(),
            "one datagram per encoded packet"
        );
        for (output, expected) in outputs.iter().zip(&frame.data) {
            let V4Output::Video { client, datagram } = output else {
                panic!("an encoded frame travels as media, never as control");
            };
            assert_eq!(*client, CLIENT);
            let parsed = decode_media_datagram(datagram).expect("the bytes are a media datagram");
            assert_eq!(parsed.header.kind, MediaKind::Video);
            assert_eq!(
                parsed.header.stream_id, stream,
                "the datagram names the stream the client was assigned"
            );
            assert_eq!(parsed.header.frame_seq, 0);
            assert_eq!(
                parsed.header.sent_us,
                captured(SEQ).sent_us,
                "the capture timestamp is carried, not invented"
            );
            assert!(parsed.header.is_keyframe());
            assert_eq!(
                parsed.payload, expected,
                "the datagram carries the encoded bytes, not a control body"
            );
        }
    }

    /// The host side for real: one iroh connection, one control stream, one
    /// media datagram. This is the test that proves the framing the client will
    /// use in the next task.
    #[tokio::test]
    async fn one_client_handshakes_and_receives_a_frame_over_iroh() {
        use iroh::endpoint::{RelayMode, presets};

        let server_endpoint = iroh::Endpoint::builder(presets::Minimal)
            .alpns(vec![ALPN_V4.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .expect("server endpoint");
        let client_endpoint = iroh::Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .expect("client endpoint");

        let (commands, seen) = RecordingCommands::new();
        let factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, commands);
        let (events, events_rx) = mpsc::channel(8);
        let host = V4Host::new(factory, config());
        // `HostSession` holds a boxed encoder factory, which is deliberately not
        // `Send`: encoders may borrow thread-local GPU state. The server and the
        // test client therefore share one task through `join!` rather than a
        // spawned task.
        let server_addr = server_endpoint.addr();
        let server = V4Server::new(server_endpoint, host, events_rx);

        let client = async {
            let timeout = Duration::from_secs(10);
            let connection =
                tokio::time::timeout(timeout, client_endpoint.connect(server_addr, ALPN_V4))
                    .await
                    .expect("the client connects")
                    .expect("a v4 connection");
            let (mut send, mut recv) = tokio::time::timeout(timeout, connection.open_bi())
                .await
                .expect("the client opens its control stream")
                .expect("a control stream");

            // Hello → the synthetic catalog.
            write_control(&mut send, &envelope(&hello()))
                .await
                .expect("hello is written");
            let bytes = tokio::time::timeout(timeout, read_control(&mut recv))
                .await
                .expect("the catalog replay arrives")
                .expect("one envelope");
            match decode(&bytes) {
                ControlMessage::WindowOpened(info) => {
                    assert_eq!(info.id, WINDOW);
                    assert_eq!(info.width, 1920);
                }
                other => panic!("expected a catalog replay, got {other:?}"),
            }
            assert!(
                !contains(&bytes, &encoded(true).data[0]),
                "a control frame carries no media payload"
            );

            // Subscribe → one stream assignment.
            write_control(&mut send, &envelope(&subscribe()))
                .await
                .expect("subscribe is written");
            let bytes = tokio::time::timeout(timeout, read_control(&mut recv))
                .await
                .expect("the assignment arrives")
                .expect("one envelope");
            let ControlMessage::StreamAssigned { stream, .. } = decode(&bytes) else {
                panic!("expected a stream assignment");
            };

            // One capture event → one datagram per packet on the media path.
            let frame = encoded(true);
            events
                .send(V4Event::Frame {
                    captured: captured(SEQ),
                    encoded: frame.clone(),
                })
                .await
                .expect("the host event loop is alive");
            let mut datagrams = Vec::new();
            for _ in 0..frame.data.len() {
                let datagram = tokio::time::timeout(timeout, connection.read_datagram())
                    .await
                    .expect("a media datagram arrives")
                    .expect("a datagram");
                datagrams.push(datagram);
            }
            datagrams.sort_by_key(|datagram| {
                decode_media_datagram(datagram)
                    .expect("media bytes")
                    .header
                    .packet_index
            });
            for (datagram, expected) in datagrams.iter().zip(&frame.data) {
                let parsed = decode_media_datagram(datagram).expect("media bytes");
                assert_eq!(parsed.header.stream_id, stream);
                assert_eq!(parsed.header.sent_us, captured(SEQ).sent_us);
                assert_eq!(parsed.payload, expected);
            }

            // A bitrate request reaches the layer's command sink and nothing
            // else.
            let update = ControlMessage::BitrateUpdate {
                window: WINDOW,
                bitrate_kbps: 2_500,
            };
            write_control(&mut send, &envelope(&update))
                .await
                .expect("the bitrate request is written");
            let mut reached = false;
            for _ in 0..100 {
                if seen
                    .lock()
                    .expect("unpoisoned")
                    .contains(&Command::Bitrate(2_500))
                {
                    reached = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(reached, "the bitrate change reached the command sink");

            connection.close(0u32.into(), b"done");
        };

        let (server_result, ()) = tokio::join!(server.run(), client);
        server_result.expect("the server serves one connection cleanly");
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        !needle.is_empty()
            && haystack
                .windows(needle.len())
                .any(|window| window == needle)
    }
}
