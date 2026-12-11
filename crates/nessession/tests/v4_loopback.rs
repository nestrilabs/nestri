//! The v4 two-client loopback acceptance harness.
//!
//! One host, two clients, one window. Both clients ask for window 7; client A
//! speaks AV1 and client B speaks H.264, so the host must create two encode
//! sessions and keep them separate for their whole life. The harness carries
//! real bytes in both directions: control messages go through
//! [`encode_envelope`] (and are decoded back before the peer sees them), media
//! travels as [`encode_media_header`] datagrams, and every client consumes the
//! bytes its own connection would have carried.
//!
//! Three things this harness deliberately does at its own layer, because the
//! production sender does not own them yet:
//!
//! - The host packetiser writes no per-frame FEC extension and emits no repair
//!   packets (`nessession::session` documents this). The harness therefore acts
//!   as the per-frame FEC sender for *both* clients: it protects each client's
//!   encoded packets with [`encode_repair`], drops one of B's data shards,
//!   recovers it with [`recover`], and re-wraps both clients' datagrams with a
//!   real [`FEC_EXT_TAG`] extension, so each client's extension path through
//!   `ClientSession` is exercised with bytes a sender will really produce.
//! - The host has no transport, so the harness moves bytes between
//!   [`HostOutput`] and [`ClientInput`] itself.
//! - The host has no capture, so the harness hands it a synthetic
//!   [`CapturedFrame`] and the mock encoder turns it into two packets.
//!
//! Codec ids are opaque on the v4 wire. The harness names the two it uses and
//! asserts on those numbers only; it does not claim the wire assigns them.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock, RwLockReadGuard};

use nesclient::v4::{ClientInput, ClientOutput, ClientSession};
use nesprotocol::v4::control::{
    AUDIO_LAYOUT_STEREO, CaptureSources, ClientProfile, ControlMessage, DecodedControl, WindowInfo,
    WindowRole,
};
use nesprotocol::v4::fec::{FEC_SCHEME_RS, FecParams, encode_repair, recover};
use nesprotocol::v4::ids::{ClientId, StreamId, WIRE_VERSION, WindowId};
use nesprotocol::v4::media::{
    FEC_EXT_LEN, FEC_EXT_TAG, FLAG_EXTENSION_PRESENT, FLAG_FEC_DATA, FLAG_FEC_REPAIR,
    FLAG_KEYFRAME, MEDIA_HEADER_LEN, MEDIA_VERSION, MediaHeader, MediaKind, StreamDescriptor,
    decode_fec_extension, decode_media_datagram, encode_fec_extension, encode_media_header,
};
use nesprotocol::v4::wire::{decode_envelope, encode_envelope, find_tlv, read_tlvs};
use nessession::{
    CapturedFrame, EncodeError, EncodedFrame, EncoderFactory, FrameEncoder, HostInput, HostOutput,
    HostSession, SessionInfo,
};

/// The one window both clients watch.
const WINDOW: WindowId = 7;
const CLIENT_A: ClientId = 1;
const CLIENT_B: ClientId = 2;

/// Codec ids are opaque `u16`s on this wire. These two are the harness's names
/// for the streams it asks for.
const AV1: u16 = 1;
const H264: u16 = 2;

/// A payload prefix no control message contains.
const MEDIA_MAGIC: &[u8] = b"NESFLOW-MEDIA-PAYLOAD";

/// The FEC policy the host announces in a stream descriptor before per-frame
/// parity exists: Reed-Solomon over the field's 256 shards, split 224 data +
/// 32 repair. Mirrors `DESCRIPTOR_FEC` in `nessession::session`, which is
/// private.
const ANNOUNCED_FEC: FecParams = FecParams {
    scheme_id: FEC_SCHEME_RS,
    data_packets: 224,
    repair_packets: 32,
    group: 0,
    group_count: 1,
    group_index: 0,
};

fn profile(codec_id: u16, initial_bitrate_kbps: u32) -> ClientProfile {
    ClientProfile {
        codec_id,
        bit_depth: 8,
        chroma: 0,
        width: 1920,
        height: 1080,
        fps: 60,
        initial_bitrate_kbps,
        audio_layouts: AUDIO_LAYOUT_STEREO,
    }
}

fn window_info() -> WindowInfo {
    WindowInfo {
        id: WINDOW,
        title: "Game".to_owned(),
        app_id: Some("game".to_owned()),
        role: WindowRole::Regular,
        width: 1920,
        height: 1080,
        focused: true,
        fullscreen: false,
        primary: true,
        sources: CaptureSources::COMPOSITOR,
        has_overlays: false,
    }
}

/// A capture timestamp the host must copy into every media header unchanged.
fn capture_sent_us(seq: u32) -> u64 {
    1_700_000_000_000_000 + u64::from(seq)
}

fn captured(seq: u32) -> CapturedFrame {
    CapturedFrame {
        window: WINDOW,
        seq,
        width: 1920,
        height: 1080,
        sent_us: capture_sent_us(seq),
        bytes: vec![seq as u8; 32],
    }
}

/// One encoded packet's payload. Codec, capture sequence and packet index are
/// all in the bytes, so a packet that reached the wrong client is visible.
fn payload(codec_id: u16, seq: u32, index: u16) -> Vec<u8> {
    let mut bytes = MEDIA_MAGIC.to_vec();
    bytes.extend_from_slice(&codec_id.to_le_bytes());
    bytes.extend_from_slice(&seq.to_le_bytes());
    bytes.extend_from_slice(&index.to_le_bytes());
    bytes.resize(bytes.len() + 8, 0xA5);
    bytes
}

/// One encoder the mock factory created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CreatedEncoder {
    id: u64,
    codec_id: u16,
    window: WindowId,
}

/// Everything the mock encoders were asked to do, in call order.
#[derive(Debug, Default)]
struct FactoryLog {
    created: Vec<CreatedEncoder>,
    /// `(encoder id, codec id, kbps)` per `set_bitrate_kbps` call.
    bitrate_calls: Vec<(u64, u16, u32)>,
    /// `(encoder id, capture seq)` per `encode` call.
    encodes: Vec<(u64, u32)>,
    /// Encoder id per `request_keyframe` call, in call order.
    keyframe_requests: Vec<u64>,
}

impl FactoryLog {
    /// Resolve the encoder created for `codec_id`. Ids are the factory's own
    /// allocation; the test never assumes they start at 1 or follow join order.
    fn encoder_for(&self, codec_id: u16) -> u64 {
        self.created
            .iter()
            .find(|encoder| encoder.codec_id == codec_id)
            .unwrap_or_else(|| panic!("the factory created no encoder for codec {codec_id}"))
            .id
    }
}

struct MockFactory {
    log: Arc<RwLock<FactoryLog>>,
    next_id: u64,
}

impl EncoderFactory for MockFactory {
    fn create(
        &mut self,
        profile: &ClientProfile,
        window: WindowId,
    ) -> Result<Box<dyn FrameEncoder>, EncodeError> {
        let id = self.next_id;
        self.next_id += 1;
        self.log
            .write()
            .expect("unpoisoned")
            .created
            .push(CreatedEncoder {
                id,
                codec_id: profile.codec_id,
                window,
            });
        Ok(Box::new(MockEncoder {
            id,
            codec_id: profile.codec_id,
            log: Arc::clone(&self.log),
        }))
    }
}

struct MockEncoder {
    id: u64,
    codec_id: u16,
    log: Arc<RwLock<FactoryLog>>,
}

impl FrameEncoder for MockEncoder {
    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
        self.log
            .write()
            .expect("unpoisoned")
            .encodes
            .push((self.id, frame.seq));
        // Two data packets per frame, as the plan specifies.
        Ok(vec![EncodedFrame {
            data: vec![
                payload(self.codec_id, frame.seq, 0),
                payload(self.codec_id, frame.seq, 1),
            ],
            keyframe: frame.seq == 1,
        }])
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), EncodeError> {
        self.log
            .write()
            .expect("unpoisoned")
            .bitrate_calls
            .push((self.id, self.codec_id, kbps));
        Ok(())
    }

    fn request_keyframe(&mut self) -> Result<(), EncodeError> {
        self.log
            .write()
            .expect("unpoisoned")
            .keyframe_requests
            .push(self.id);
        Ok(())
    }
}

/// Encode one control message exactly as the reliable stream would carry it.
fn encode_control(message: &ControlMessage) -> Vec<u8> {
    let envelope = message.encode().expect("control message encodes");
    let mut bytes = Vec::new();
    encode_envelope(&mut bytes, &envelope).expect("envelope encodes");
    bytes
}

/// Decode one control envelope exactly as the peer's stream reader would, so a
/// caller can prove the bytes survived a round trip rather than reusing the
/// struct it started with.
fn decode_control(bytes: &[u8]) -> ControlMessage {
    let envelope = decode_envelope(bytes).expect("a well-formed control envelope");
    assert!(
        (0x0100..=0x01FF).contains(&envelope.kind),
        "control kind {:#06x} is in the control block",
        envelope.kind
    );
    match ControlMessage::decode(&envelope).expect("a known control message") {
        DecodedControl::Message(message) => message,
        DecodedControl::Unknown { kind, .. } => {
            panic!("control kind {kind:#06x} is not one this build names")
        }
    }
}

/// One decoded frame as a client produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReceivedFrame {
    window: WindowId,
    stream: StreamId,
    header: MediaHeader,
    extensions: Vec<u8>,
    data: Vec<u8>,
}

fn received_frames(outputs: Vec<ClientOutput>) -> Vec<ReceivedFrame> {
    outputs
        .into_iter()
        .map(|output| match output {
            ClientOutput::Frame {
                window,
                stream,
                header,
                extensions,
                data,
            } => ReceivedFrame {
                window,
                stream,
                header,
                extensions,
                data,
            },
            other => panic!("expected a decoded frame, got {other:?}"),
        })
        .collect()
}

/// Order frames by their own packet index. Datagram arrival order is not a
/// contract, so the test never relies on the order a client emitted them.
fn sorted_frames(mut frames: Vec<ReceivedFrame>) -> Vec<ReceivedFrame> {
    frames.sort_by_key(|frame| frame.header.packet_index);
    frames
}

/// The host and the two client cores, wired together with bytes.
struct Loopback {
    host: HostSession,
    clients: BTreeMap<ClientId, ClientSession>,
    log: Arc<RwLock<FactoryLog>>,
    /// Every control envelope the harness put on a host-to-client connection.
    control_bytes: Vec<Vec<u8>>,
    /// Every control envelope the harness put on a client-to-host connection.
    client_control_bytes: Vec<Vec<u8>>,
}

impl Loopback {
    fn new() -> Self {
        let log = Arc::new(RwLock::new(FactoryLog::default()));
        let mut host = HostSession::new(MockFactory {
            log: Arc::clone(&log),
            next_id: 1,
        });
        // Seed the catalog before any client connects. The catalog is the
        // host's; the clients learn it from the handshake replay.
        let outputs = host.window_opened(window_info());
        assert!(
            outputs.is_empty(),
            "a window opened before any client connected addresses nobody"
        );
        assert_eq!(host.window_count(), 1);

        Self {
            host,
            clients: BTreeMap::new(),
            log,
            control_bytes: Vec::new(),
            client_control_bytes: Vec::new(),
        }
    }

    fn client(&mut self, id: ClientId) -> &mut ClientSession {
        self.clients.get_mut(&id).expect("client joined")
    }

    fn log(&self) -> RwLockReadGuard<'_, FactoryLog> {
        self.log.read().expect("unpoisoned")
    }

    /// Join one client: the client core's own handshake, catalog replay, then
    /// select window 7.
    fn join(&mut self, client: ClientId, codec_id: u16, bitrate_kbps: u32) {
        let profile = profile(codec_id, bitrate_kbps);
        self.clients
            .insert(client, ClientSession::new(profile.clone()));

        // The handshake is the client core's, not the harness's: ask the
        // session for it and put its bytes on the connection like any other
        // control output.
        let hello = self.client(client).hello();
        assert_eq!(hello.len(), 1, "the client core owns the handshake");
        let host_outputs = self.send_client_outputs(client, hello);
        assert!(
            matches!(
                decode_control(
                    self.client_control_bytes
                        .last()
                        .expect("the handshake went through the byte loop")
                ),
                ControlMessage::Hello {
                    version: WIRE_VERSION,
                    ..
                }
            ),
            "the handshake survived the byte loop as a Hello"
        );
        let delivered = self.deliver_control(host_outputs);
        assert!(
            delivered.contains_key(&client),
            "the handshake must replay the catalog to its client"
        );
        assert!(
            self.client(client).hello().is_empty(),
            "the client core greets the host exactly once"
        );

        // The catalog is metadata; it must not have subscribed anything.
        assert_eq!(self.client(client).catalog().len(), 1);
        assert!(
            self.client(client).subscription(WINDOW).is_none(),
            "receiving the catalog is not selecting a window"
        );

        let outputs = self.client(client).select(WINDOW);
        assert_eq!(outputs.len(), 1, "selection emits exactly one subscribe");
        let host_outputs = self.send_client_outputs(client, outputs);
        let delivered = self.deliver_control(host_outputs);
        assert!(
            delivered.contains_key(&client),
            "the host must answer the subscription"
        );
    }

    /// Put a client's outbound control outputs on its connection as envelope
    /// bytes, decode them back, and hand the decoded message to the host.
    ///
    /// This is the client-to-host half of the control channel: the host never
    /// sees the `ClientOutput` struct, only what its bytes decode to.
    fn send_client_outputs(
        &mut self,
        client: ClientId,
        outputs: Vec<ClientOutput>,
    ) -> Vec<HostOutput> {
        let mut host_outputs = Vec::new();
        for output in outputs {
            let message = match output {
                ClientOutput::Hello {
                    version,
                    features,
                    profile,
                } => ControlMessage::Hello {
                    version,
                    features,
                    profile,
                },
                ClientOutput::Subscribe { window, profile } => {
                    ControlMessage::Subscribe { window, profile }
                }
                ClientOutput::Unsubscribe { window } => ControlMessage::Unsubscribe { window },
                ClientOutput::BitrateUpdate { window, kbps } => ControlMessage::BitrateUpdate {
                    window,
                    bitrate_kbps: kbps,
                },
                ClientOutput::RequestKeyframe { window, stream } => {
                    ControlMessage::RequestKeyframe { window, stream }
                }
                other => panic!("client emitted {other:?} on the control path"),
            };
            let bytes = encode_control(&message);
            self.client_control_bytes.push(bytes.clone());
            let decoded = decode_control(&bytes);
            host_outputs.extend(self.host.handle(HostInput::Control {
                client,
                message: decoded,
            }));
        }
        host_outputs
    }

    /// Put each host control message on its client's connection as envelope
    /// bytes, and return what the client decoded.
    fn deliver_control(
        &mut self,
        outputs: Vec<HostOutput>,
    ) -> BTreeMap<ClientId, Vec<ClientOutput>> {
        let mut by_client: BTreeMap<ClientId, Vec<ClientOutput>> = BTreeMap::new();
        for output in outputs {
            match output {
                HostOutput::Control { client, message } => {
                    let bytes = encode_control(&message);
                    self.control_bytes.push(bytes.clone());
                    let decoded = self
                        .clients
                        .get_mut(&client)
                        .expect("addressed client is connected")
                        .handle(ClientInput::ControlBytes(bytes))
                        .expect("a control envelope decodes")
                        .outputs;
                    by_client.entry(client).or_default().extend(decoded);
                }
                HostOutput::Video { .. } | HostOutput::Audio { .. } => {
                    panic!("media was produced on a control-only step")
                }
                HostOutput::EncodeQueued { .. } | HostOutput::EncodeReleased { .. } => {
                    panic!("encode bookkeeping is not a wire output")
                }
            }
        }
        by_client
    }

    /// Put each host media datagram on its client's connection, and return
    /// what the client decoded.
    ///
    /// This is the transport: a datagram goes only to the client the host
    /// addressed it to, decoded as media and never as a control envelope. A
    /// control message appearing on this path is a panic, not a warning.
    fn deliver_media(&mut self, outputs: Vec<HostOutput>) -> BTreeMap<ClientId, Vec<ClientOutput>> {
        let mut by_client: BTreeMap<ClientId, Vec<ClientOutput>> = BTreeMap::new();
        for output in outputs {
            match output {
                HostOutput::Video { client, datagram } => {
                    let parsed = decode_media_datagram(&datagram).expect("a media datagram");
                    assert_eq!(parsed.header.kind, MediaKind::Video);
                    assert!(
                        parsed.payload.starts_with(MEDIA_MAGIC),
                        "the media path carries payload bytes, not control fields"
                    );
                    let decoded = self
                        .clients
                        .get_mut(&client)
                        .expect("addressed client is connected")
                        .handle(ClientInput::MediaDatagram(datagram))
                        .expect("a media datagram never fails the session")
                        .outputs;
                    by_client.entry(client).or_default().extend(decoded);
                }
                HostOutput::Control { .. } | HostOutput::Audio { .. } => {
                    panic!("only video datagrams are expected on the media step")
                }
                HostOutput::EncodeQueued { .. } | HostOutput::EncodeReleased { .. } => {
                    panic!("encode bookkeeping is not a media datagram")
                }
            }
        }
        by_client
    }

    /// Feed harness-built protected datagrams to one client and return the
    /// frames it produced, ordered by packet index.
    fn feed_protected(&mut self, client: ClientId, datagrams: Vec<Vec<u8>>) -> Vec<ReceivedFrame> {
        let mut outputs = Vec::new();
        for datagram in datagrams {
            outputs.extend(
                self.client(client)
                    .handle(ClientInput::MediaDatagram(datagram))
                    .expect("a protected datagram is media")
                    .outputs,
            );
        }
        sorted_frames(received_frames(outputs))
    }
}

/// The per-packet fields a sender chooses.
struct Packet<'a> {
    index: u16,
    keyframe: bool,
    repair: bool,
    payload: &'a [u8],
}

/// A datagram the harness builds as a per-frame FEC sender would.
///
/// This is a sender stand-in: Plan 3 owns the real one. It writes exactly the
/// header and extension a sender will write. `keyframe` is the frame's own
/// flag, so a repair packet (index >= K) is never marked as a keyframe.
fn protected_datagram(
    stream: StreamId,
    frame_seq: u32,
    packet_count: u16,
    fec: &FecParams,
    packet: Packet<'_>,
) -> Vec<u8> {
    let mut extensions = Vec::new();
    encode_fec_extension(&mut extensions, fec);
    assert_eq!(extensions.len(), FEC_EXT_LEN);

    let header = MediaHeader {
        version: MEDIA_VERSION,
        kind: MediaKind::Video,
        flags: (if packet.keyframe { FLAG_KEYFRAME } else { 0 })
            | FLAG_EXTENSION_PRESENT
            | if packet.repair {
                FLAG_FEC_REPAIR
            } else {
                FLAG_FEC_DATA
            },
        reserved: 0,
        stream_id: stream,
        frame_seq,
        packet_index: packet.index,
        packet_count,
        sent_us: 0,
        ext_len: extensions.len() as u16,
    };
    let mut datagram =
        Vec::with_capacity(MEDIA_HEADER_LEN + extensions.len() + packet.payload.len());
    encode_media_header(&mut datagram, &header);
    datagram.extend_from_slice(&extensions);
    datagram.extend_from_slice(packet.payload);
    datagram
}

/// Assert one frame's extension area is the FEC extension the sender wrote,
/// and that the media path preserved it byte for byte.
fn assert_fec_extension(frame: &ReceivedFrame, expected: &FecParams) {
    let mut bytes = Vec::new();
    encode_fec_extension(&mut bytes, expected);
    assert_eq!(
        frame.extensions, bytes,
        "the extension area survived the client's media path byte for byte"
    );
    let tlvs = read_tlvs(&frame.extensions).expect("an extension TLV list");
    let value = find_tlv(&tlvs, FEC_EXT_TAG).expect("the FEC extension tag");
    assert_eq!(
        decode_fec_extension(value).expect("the FEC group parameters"),
        *expected
    );
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// The two host sessions the test works with.
#[derive(Clone)]
struct Sessions {
    a: SessionInfo,
    b: SessionInfo,
}

/// Join both clients and assert the host gave each its own session, stream and
/// encoder. Returns the two sessions for the later phases.
fn join_both(loopback: &mut Loopback) -> Sessions {
    loopback.join(CLIENT_A, AV1, 4_000);
    loopback.join(CLIENT_B, H264, 5_000);

    let a = loopback
        .host
        .session(CLIENT_A, WINDOW)
        .expect("client A's encode session");
    let b = loopback
        .host
        .session(CLIENT_B, WINDOW)
        .expect("client B's encode session");

    assert_ne!(a.session_id, b.session_id, "one session per client");
    assert_ne!(a.stream_id, b.stream_id, "one media stream per client");
    assert_eq!(a.client, CLIENT_A);
    assert_eq!(b.client, CLIENT_B);
    assert_eq!(a.window, WINDOW);
    assert_eq!(b.window, WINDOW);
    assert_eq!(a.profile.codec_id, AV1);
    assert_eq!(b.profile.codec_id, H264);
    assert_eq!(loopback.host.session_count(), 2);

    // The factory made one encoder per client. Compare the multiset, not the
    // ids: the factory's numbering and the join order are not a contract.
    {
        let log = loopback.log();
        let mut created: Vec<(u16, WindowId)> = log
            .created
            .iter()
            .map(|encoder| (encoder.codec_id, encoder.window))
            .collect();
        created.sort_unstable();
        assert_eq!(
            created,
            vec![(AV1, WINDOW), (H264, WINDOW)],
            "one encoder per client, not one per window"
        );
    }
    assert_ne!(
        loopback.log().encoder_for(AV1),
        loopback.log().encoder_for(H264),
        "the clients hold distinct encoder instances"
    );

    // A new session is born asking for a keyframe, so its first frame is
    // independently decodable. Each client's encoder is asked exactly once.
    {
        let mut keyed = loopback.log().keyframe_requests.clone();
        let mut expected = vec![
            loopback.log().encoder_for(AV1),
            loopback.log().encoder_for(H264),
        ];
        keyed.sort_unstable();
        expected.sort_unstable();
        assert_eq!(
            keyed, expected,
            "the host requested a keyframe on both new sessions"
        );
    }

    // Each client routed its assignment to its own stream.
    assert_eq!(
        loopback
            .client(CLIENT_A)
            .subscription(WINDOW)
            .expect("A's subscription")
            .stream,
        Some(a.stream_id)
    );
    assert_eq!(
        loopback
            .client(CLIENT_B)
            .subscription(WINDOW)
            .expect("B's subscription")
            .stream,
        Some(b.stream_id)
    );

    Sessions { a, b }
}

/// The client-visible stream descriptor must name the host session that sent
/// it, not merely some session.
fn assert_descriptors(loopback: &mut Loopback, sessions: &Sessions) {
    let mut descriptors = Vec::new();
    for (client, session, codec, bitrate) in [
        (CLIENT_A, &sessions.a, AV1, 4_000u32),
        (CLIENT_B, &sessions.b, H264, 5_000),
    ] {
        let state = loopback
            .client(client)
            .stream(session.stream_id)
            .expect("an assigned stream");
        let StreamDescriptor::Video(video) = &state.descriptor else {
            panic!("client {client} was assigned a non-video descriptor");
        };
        assert_eq!(video.stream_id, session.stream_id);
        assert_eq!(video.window, WINDOW);
        assert_eq!(
            video.session_id, session.session_id,
            "client {client}'s descriptor names the session the host created"
        );
        assert_eq!(video.codec_id, codec);
        assert_eq!(video.bit_depth, 8);
        assert_eq!(video.width, 1920);
        assert_eq!(video.height, 1080);
        assert_eq!(video.fps, 60);
        assert_eq!(video.bitrate_kbps, bitrate);
        assert_eq!(
            video.fec, ANNOUNCED_FEC,
            "the descriptor announces the host's FEC policy"
        );
        descriptors.push(video.session_id);
    }
    assert_ne!(
        descriptors[0], descriptors[1],
        "the two descriptors name different sessions"
    );
    assert_eq!(
        descriptors,
        vec![sessions.a.session_id, sessions.b.session_id]
    );
}

/// A's bitrate change must reach A's encoder and nothing on B.
fn assert_bitrate_isolation(loopback: &mut Loopback, sessions: &Sessions) {
    let a_encoder = loopback.log().encoder_for(AV1);
    let b_encoder = loopback.log().encoder_for(H264);

    let updates = loopback.client(CLIENT_A).request_bitrate(WINDOW, 2_500);
    assert_eq!(
        updates,
        vec![ClientOutput::BitrateUpdate {
            window: WINDOW,
            kbps: 2_500
        }]
    );
    let host_outputs = loopback.send_client_outputs(CLIENT_A, updates);
    assert!(host_outputs.is_empty(), "a bitrate change needs no reply");

    let a_after = loopback
        .host
        .session(CLIENT_A, WINDOW)
        .expect("A's session");
    let b_after = loopback
        .host
        .session(CLIENT_B, WINDOW)
        .expect("B's session");
    assert_eq!(a_after.bitrate_kbps, 2_500, "A's target moved");
    assert_eq!(b_after.bitrate_kbps, 5_000, "B's target did not move");
    assert_eq!(
        b_after, sessions.b,
        "B's session is unchanged in every field"
    );
    assert_eq!(a_after.session_id, sessions.a.session_id);
    assert_eq!(a_after.profile.codec_id, AV1);
    assert_eq!(
        loopback.log().bitrate_calls,
        vec![(a_encoder, AV1, 2_500)],
        "set_bitrate_kbps ran on A's encoder only"
    );
    assert!(
        !loopback
            .log()
            .bitrate_calls
            .iter()
            .any(|(id, _, _)| *id == b_encoder),
        "B's encoder was never retargeted"
    );
}

/// Client A's receiver report must travel the control envelope and land on A's
/// session only. B has measured nothing, so B acquires no sample.
fn assert_feedback_reaches_only_a(loopback: &mut Loopback) {
    let output = loopback.client(CLIENT_A).report(0);
    let ClientOutput::Feedback(report) = output else {
        panic!("report() emits a feedback output");
    };
    assert_eq!(report.sample_seq, 0);
    assert_eq!(report.samples.len(), 1, "A has exactly one assigned stream");
    let stream = report.samples[0].stream_id;
    assert_eq!(
        stream,
        loopback
            .host
            .session(CLIENT_A, WINDOW)
            .expect("A's session")
            .stream_id
    );

    // The report is evidence, so it travels as a control envelope and is
    // decoded back before the host sees it.
    let bytes = encode_control(&ControlMessage::ReceiverReport(report));
    loopback.client_control_bytes.push(bytes.clone());
    let decoded = decode_control(&bytes);
    assert!(matches!(decoded, ControlMessage::ReceiverReport(_)));

    let outputs = loopback.host.handle(HostInput::Control {
        client: CLIENT_A,
        message: decoded,
    });
    assert!(outputs.is_empty(), "a report needs no reply");

    assert_eq!(
        loopback.host.latest_sample_seq(CLIENT_A, WINDOW),
        Some(0),
        "A's session accepted report 0"
    );
    assert_eq!(
        loopback
            .host
            .latest_sample(CLIENT_A, WINDOW)
            .map(|sample| sample.stream_id),
        Some(stream)
    );
    assert_eq!(
        loopback.host.latest_sample_seq(CLIENT_B, WINDOW),
        None,
        "B has measured nothing and acquires no sample"
    );
    assert!(loopback.host.latest_sample(CLIENT_B, WINDOW).is_none());
}

/// The packets each client received for one captured frame, ordered.
struct FramePair {
    a: Vec<ReceivedFrame>,
    b: Vec<ReceivedFrame>,
}

/// One captured frame must reach both clients, each on its own stream, with
/// the media header intact. The host still emits no extension area; that is
/// asserted separately from the harness-built protected frames.
fn assert_frame_reaches_both(loopback: &mut Loopback, sessions: &Sessions) -> FramePair {
    let outputs = loopback.host.handle(HostInput::Frame(captured(1)));
    let mut per_client: BTreeMap<ClientId, usize> = BTreeMap::new();
    for output in &outputs {
        if let HostOutput::Video { client, .. } = output {
            *per_client.entry(*client).or_default() += 1;
        }
    }
    // Sessions live in a hash map, so the host's output order is not a
    // contract. Each client must get its own two packets, in any order.
    assert_eq!(
        per_client,
        BTreeMap::from([(CLIENT_A, 2), (CLIENT_B, 2)]),
        "each client receives its own two packets for the one captured frame"
    );
    let mut encodes = loopback.log().encodes.clone();
    encodes.sort_unstable();
    assert_eq!(
        encodes,
        vec![
            (loopback.log().encoder_for(AV1), 1),
            (loopback.log().encoder_for(H264), 1),
        ]
    );

    let mut delivered = loopback.deliver_media(outputs);
    let a = sorted_frames(received_frames(
        delivered.remove(&CLIENT_A).expect("A received its frame"),
    ));
    let b = sorted_frames(received_frames(
        delivered.remove(&CLIENT_B).expect("B received its frame"),
    ));
    assert!(delivered.is_empty());

    for (client, frames, stream, codec) in [
        (CLIENT_A, &a, sessions.a.stream_id, AV1),
        (CLIENT_B, &b, sessions.b.stream_id, H264),
    ] {
        assert_eq!(frames.len(), 2, "two packets for client {client}");
        assert_eq!(
            frames
                .iter()
                .map(|frame| frame.header.packet_index)
                .collect::<Vec<_>>(),
            vec![0, 1],
            "the packets cover the frame's indexes"
        );
        for frame in frames {
            let index = frame.header.packet_index;
            assert_eq!(frame.window, WINDOW);
            assert_eq!(frame.stream, stream, "client {client}'s own stream");
            assert_eq!(frame.header.kind, MediaKind::Video);
            assert_eq!(frame.header.stream_id, stream);
            assert_eq!(frame.header.frame_seq, 0, "each session starts at 0");
            assert_eq!(frame.header.packet_count, 2);
            assert_eq!(
                frame.header.sent_us,
                capture_sent_us(1),
                "client {client} sees the caller's capture timestamp, not a zero"
            );
            assert!(
                frame.header.is_keyframe(),
                "capture sequence 1 is a keyframe"
            );
            assert!(
                frame.extensions.is_empty(),
                "the current host packetiser writes no extension area"
            );
            assert_eq!(
                frame.data,
                payload(codec, 1, index),
                "client {client} got the packet its own encoder produced"
            );
        }
        let state = loopback
            .client(client)
            .stream(stream)
            .expect("an assigned stream");
        assert_eq!(state.frames, 1, "two packets count as one frame");
        assert_eq!(state.datagrams, 2);
        assert_eq!(loopback.client(client).ignored_media_datagrams(), 0);
    }

    // The two clients were encoded separately, so their bytes differ.
    assert_ne!(a[0].data, b[0].data);

    FramePair { a, b }
}

/// Protect each client's frame with its own FEC group, drop one of B's data
/// shards, recover it, and prove both extension paths carry that client's
/// parameters and nothing else's.
///
/// Returns every media payload the phase put on a connection, for the later
/// control-path scan.
fn assert_fec_and_extensions(
    loopback: &mut Loopback,
    sessions: &Sessions,
    frames: &FramePair,
) -> Vec<Vec<u8>> {
    let a_payloads: Vec<Vec<u8>> = frames.a.iter().map(|frame| frame.data.clone()).collect();
    let b_payloads: Vec<Vec<u8>> = frames.b.iter().map(|frame| frame.data.clone()).collect();

    // ── A's own group ───────────────────────────────────────────────────
    let a_fec = FecParams {
        scheme_id: FEC_SCHEME_RS,
        data_packets: 2,
        repair_packets: 1,
        group: 4,
        group_count: 1,
        group_index: 0,
    };
    let a_repair = encode_repair(&a_payloads, 1).expect("one repair shard for A");
    assert_eq!(a_repair.len(), 1);
    let a_datagrams = vec![
        protected_datagram(
            sessions.a.stream_id,
            0,
            3,
            &a_fec,
            Packet {
                index: 0,
                keyframe: true,
                repair: false,
                payload: &a_payloads[0],
            },
        ),
        protected_datagram(
            sessions.a.stream_id,
            0,
            3,
            &a_fec,
            Packet {
                index: 1,
                keyframe: true,
                repair: false,
                payload: &a_payloads[1],
            },
        ),
        protected_datagram(
            sessions.a.stream_id,
            0,
            3,
            &a_fec,
            Packet {
                index: 2,
                keyframe: false,
                repair: true,
                payload: &a_repair[0],
            },
        ),
    ];
    let a_protected = loopback.feed_protected(CLIENT_A, a_datagrams);
    assert_eq!(a_protected.len(), 3, "A's data and repair packets arrived");
    for frame in &a_protected {
        assert_eq!(frame.window, WINDOW);
        assert_eq!(frame.stream, sessions.a.stream_id);
        assert_eq!(frame.header.frame_seq, 0);
        assert_eq!(frame.header.packet_count, 3, "K + R");
        assert_eq!(
            frame.header.is_keyframe(),
            frame.header.packet_index < 2,
            "only the frame's data packets carry the keyframe flag"
        );
        assert_eq!(frame.header.is_repair(), frame.header.packet_index == 2);
        // A's extension round-trips A's parameters, not B's.
        assert_fec_extension(frame, &a_fec);
    }
    assert_eq!(
        a_protected[0].data, a_payloads[0],
        "A's protected data packets still carry A's payload"
    );
    assert_eq!(a_protected[1].data, a_payloads[1]);

    // Snapshot A before B's loss and repair: none of that work may touch it.
    let a_before = loopback
        .host
        .session(CLIENT_A, WINDOW)
        .expect("A's session");
    let a_stream_before = loopback
        .client(CLIENT_A)
        .stream(sessions.a.stream_id)
        .cloned()
        .expect("A's stream state");

    // ── B's group: one lost data shard, recovered ───────────────────────
    let b_fec = FecParams {
        scheme_id: FEC_SCHEME_RS,
        data_packets: 2,
        repair_packets: 1,
        group: 9,
        group_count: 1,
        group_index: 0,
    };
    assert_ne!(a_fec, b_fec, "each client's group is its own");
    let b_repair = encode_repair(&b_payloads, 1).expect("one repair shard for B");
    assert_eq!(b_repair.len(), 1);

    let mut shards: Vec<Option<Vec<u8>>> = vec![
        Some(b_payloads[0].clone()),
        None, // the lost data shard
        Some(b_repair[0].clone()),
    ];
    let rebuilt = recover(&mut shards, 2, 1).expect("one loss is recoverable");
    assert_eq!(rebuilt, 1, "exactly the lost data shard was rebuilt");
    assert_eq!(
        shards[1].as_ref(),
        Some(&b_payloads[1]),
        "the recovered shard is byte-identical to B's original packet"
    );

    let b_datagrams = vec![
        protected_datagram(
            sessions.b.stream_id,
            0,
            3,
            &b_fec,
            Packet {
                index: 0,
                keyframe: true,
                repair: false,
                payload: &b_payloads[0],
            },
        ),
        protected_datagram(
            sessions.b.stream_id,
            0,
            3,
            &b_fec,
            Packet {
                index: 2,
                keyframe: false,
                repair: true,
                payload: &b_repair[0],
            },
        ),
        // The receiver rebuilds the lost shard and hands it on as the packet
        // it originally was.
        protected_datagram(
            sessions.b.stream_id,
            0,
            3,
            &b_fec,
            Packet {
                index: 1,
                keyframe: true,
                repair: false,
                payload: shards[1].as_deref().expect("the recovered data shard"),
            },
        ),
    ];
    let b_protected = loopback.feed_protected(CLIENT_B, b_datagrams);
    assert_eq!(b_protected.len(), 3);

    let data_frame = b_protected
        .iter()
        .find(|frame| frame.header.packet_index == 0)
        .expect("the surviving data packet");
    let recovered_frame = b_protected
        .iter()
        .find(|frame| frame.header.packet_index == 1)
        .expect("the recovered data packet");
    let repair_frame = b_protected
        .iter()
        .find(|frame| frame.header.packet_index == 2)
        .expect("the repair packet");

    assert_eq!(data_frame.data, b_payloads[0]);
    assert_eq!(
        recovered_frame.data, b_payloads[1],
        "the recovered shard reaches the client as B's original packet"
    );
    assert_eq!(repair_frame.data, b_repair[0]);
    assert!(!data_frame.header.is_repair());
    assert!(!recovered_frame.header.is_repair());
    assert!(repair_frame.header.is_repair());
    assert_eq!(data_frame.header.packet_count, 3, "K + R");
    assert_eq!(repair_frame.header.frame_seq, 0);
    for frame in &b_protected {
        assert_eq!(frame.stream, sessions.b.stream_id);
        assert_eq!(frame.window, WINDOW);
        assert_eq!(
            frame.header.is_keyframe(),
            frame.header.packet_index < 2,
            "a repair packet is not a keyframe"
        );
        assert_fec_extension(frame, &b_fec);
    }

    // ── A's host session and routed stream are untouched ────────────────
    assert_eq!(
        loopback.host.session(CLIENT_A, WINDOW),
        Some(a_before),
        "B's FEC work changed nothing on A's session"
    );
    assert_eq!(
        loopback.client(CLIENT_A).stream(sessions.a.stream_id),
        Some(&a_stream_before),
        "A's routed stream is unchanged"
    );

    let mut payloads = a_payloads;
    payloads.extend(a_repair);
    payloads.extend(b_payloads);
    payloads.extend(b_repair);
    payloads.extend(shards.into_iter().flatten());
    payloads
}

/// After B's loss and repair, the next capture must still reach A as exactly
/// its own two packets, with B advancing independently on its own stream.
///
/// This is the isolation claim that a "nothing touched A" snapshot of the FEC
/// block cannot make: it drives the host again, through both encoders.
fn assert_second_frame_is_isolated(loopback: &mut Loopback, sessions: &Sessions) -> Vec<Vec<u8>> {
    let a_before = loopback
        .client(CLIENT_A)
        .stream(sessions.a.stream_id)
        .cloned()
        .expect("A's stream state");
    let b_before = loopback
        .client(CLIENT_B)
        .stream(sessions.b.stream_id)
        .cloned()
        .expect("B's stream state");

    let outputs = loopback.host.handle(HostInput::Frame(captured(2)));
    assert!(
        !outputs
            .iter()
            .any(|output| matches!(output, HostOutput::Control { .. })),
        "a captured frame produces media outputs only"
    );
    let mut per_client: BTreeMap<ClientId, usize> = BTreeMap::new();
    for output in &outputs {
        if let HostOutput::Video { client, .. } = output {
            *per_client.entry(*client).or_default() += 1;
        }
    }
    assert_eq!(
        per_client,
        BTreeMap::from([(CLIENT_A, 2), (CLIENT_B, 2)]),
        "B's repaired frame did not duplicate or starve A's packets"
    );

    let mut delivered = loopback.deliver_media(outputs);
    let a = sorted_frames(received_frames(
        delivered.remove(&CLIENT_A).expect("A received its frame"),
    ));
    let b = sorted_frames(received_frames(
        delivered.remove(&CLIENT_B).expect("B received its frame"),
    ));
    assert!(delivered.is_empty());

    for (client, frames, stream, codec) in [
        (CLIENT_A, &a, sessions.a.stream_id, AV1),
        (CLIENT_B, &b, sessions.b.stream_id, H264),
    ] {
        assert_eq!(frames.len(), 2, "two packets for client {client}");
        assert_eq!(
            frames
                .iter()
                .map(|frame| frame.header.packet_index)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        for frame in frames {
            let index = frame.header.packet_index;
            assert_eq!(frame.stream, stream);
            assert_eq!(frame.header.frame_seq, 1, "the session's second frame");
            assert_eq!(frame.header.packet_count, 2);
            assert_eq!(
                frame.header.sent_us,
                capture_sent_us(2),
                "client {client} sees the second capture's timestamp"
            );
            assert!(!frame.header.is_keyframe(), "capture sequence 2 is a delta");
            assert!(
                frame.extensions.is_empty(),
                "the host still writes no extension area, on either stream"
            );
            assert_eq!(frame.data, payload(codec, 2, index));
        }
    }

    let a_after = loopback
        .client(CLIENT_A)
        .stream(sessions.a.stream_id)
        .cloned()
        .expect("A's stream state");
    let b_after = loopback
        .client(CLIENT_B)
        .stream(sessions.b.stream_id)
        .cloned()
        .expect("B's stream state");
    assert_eq!(
        a_after.datagrams,
        a_before.datagrams + 2,
        "A advanced by exactly its own two packets"
    );
    assert_eq!(a_after.frames, a_before.frames + 1);
    assert_eq!(
        b_after.datagrams,
        b_before.datagrams + 2,
        "B advanced by exactly its own two packets"
    );
    assert_eq!(b_after.frames, b_before.frames + 1);
    assert_eq!(a_after.last_frame_seq, Some(1));
    assert_eq!(b_after.last_frame_seq, Some(1));

    let mut payloads: Vec<Vec<u8>> = a.iter().map(|frame| frame.data.clone()).collect();
    payloads.extend(b.iter().map(|frame| frame.data.clone()));
    payloads
}

/// The control channel must not be able to carry media, including control
/// traffic produced while media already exists on the connections.
fn assert_control_path_carries_no_media(loopback: &mut Loopback, media_payloads: &[Vec<u8>]) {
    assert!(!media_payloads.is_empty());

    // Generate real control traffic now that media has been delivered. A
    // client bitrate request needs no host reply, so both sides' new envelopes
    // are exactly what this turn of the loop produced.
    let host_before = loopback.control_bytes.len();
    let client_before = loopback.client_control_bytes.len();
    let updates = loopback.client(CLIENT_A).request_bitrate(WINDOW, 2_000);
    assert_eq!(updates.len(), 1);
    let host_outputs = loopback.send_client_outputs(CLIENT_A, updates);
    assert!(host_outputs.is_empty(), "a bitrate change needs no reply");
    assert_eq!(
        loopback
            .host
            .session(CLIENT_A, WINDOW)
            .expect("A's session")
            .bitrate_kbps,
        2_000
    );

    let new_client = loopback.client_control_bytes[client_before..].to_vec();
    let new_host = loopback.control_bytes[host_before..].to_vec();
    assert!(
        !new_client.is_empty(),
        "a control envelope was produced while media existed"
    );

    // The client's request is a control message all the way through the bytes.
    assert_eq!(
        decode_control(&new_client[0]),
        ControlMessage::BitrateUpdate {
            window: WINDOW,
            bitrate_kbps: 2_000
        }
    );

    for bytes in new_client.iter().chain(new_host.iter()) {
        let envelope = decode_envelope(bytes).expect("a well-formed control envelope");
        assert!(
            (0x0100..=0x01FF).contains(&envelope.kind),
            "control kind {:#06x} is in the control block",
            envelope.kind
        );
        assert!(
            !contains(bytes, MEDIA_MAGIC),
            "media magic bytes appeared in a control envelope"
        );
        for payload in media_payloads {
            assert!(
                !contains(bytes, payload),
                "a media payload was carried inside a control envelope"
            );
        }
    }

    // Every envelope recorded in the session is a control message, on both
    // directions of the channel.
    for bytes in loopback
        .control_bytes
        .iter()
        .chain(loopback.client_control_bytes.iter())
    {
        let _ = decode_control(bytes);
    }
}

#[test]
fn two_clients_decode_the_same_window_with_independent_sessions() {
    let mut loopback = Loopback::new();
    let sessions = join_both(&mut loopback);
    assert_descriptors(&mut loopback, &sessions);
    assert_bitrate_isolation(&mut loopback, &sessions);
    assert_feedback_reaches_only_a(&mut loopback);

    let frames = assert_frame_reaches_both(&mut loopback, &sessions);
    let mut media_payloads = assert_fec_and_extensions(&mut loopback, &sessions, &frames);
    media_payloads.extend(assert_second_frame_is_isolated(&mut loopback, &sessions));
    assert_control_path_carries_no_media(&mut loopback, &media_payloads);
}
