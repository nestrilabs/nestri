//! The v4 two-client loopback acceptance harness.
//!
//! One host, two clients, one window. Both clients ask for window 7; client A
//! speaks AV1 and client B speaks H.264, so the host must create two encode
//! sessions and keep them separate for their whole life. The harness carries
//! real bytes: control messages go through [`encode_envelope`], media travels
//! as [`encode_media_header`] datagrams, and every client consumes the bytes
//! its own connection would have carried.
//!
//! Three things this harness deliberately does at its own layer, because the
//! production sender does not own them yet:
//!
//! - The host packetiser writes no per-frame FEC extension and emits no repair
//!   packets (`nessession::session` documents this). The harness therefore acts
//!   as B's FEC sender: it protects B's encoded packets with
//!   [`encode_repair`], drops one data shard, and recovers it with [`recover`].
//!   It then re-wraps B's datagrams with a real [`FEC_EXT_TAG`] extension, so
//!   the extension path through `ClientSession` is exercised with bytes a
//!   sender will really produce.
//! - The host has no transport, so the harness moves bytes between
//!   [`HostOutput`] and [`ClientInput`] itself.
//! - The host has no capture, so the harness hands it a synthetic
//!   [`CapturedFrame`] and the mock encoder turns it into two packets.
//!
//! Codec ids are opaque on the v4 wire. The harness names the two it uses and
//! asserts on those numbers only; it does not claim the wire assigns them.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use nesclient::v4::{ClientInput, ClientOutput, ClientSession};
use nesprotocol::v4::control::{
    AUDIO_LAYOUT_STEREO, CaptureSources, ClientProfile, ControlMessage, WindowInfo, WindowRole,
};
use nesprotocol::v4::fec::{FEC_SCHEME_RS, FecParams, encode_repair, recover};
use nesprotocol::v4::ids::{ClientId, StreamId, WIRE_VERSION, WindowId};
use nesprotocol::v4::media::{
    FEC_EXT_LEN, FEC_EXT_TAG, FLAG_EXTENSION_PRESENT, FLAG_FEC_DATA, FLAG_FEC_REPAIR,
    FLAG_KEYFRAME, MEDIA_VERSION, MediaHeader, MediaKind, decode_fec_extension,
    decode_media_datagram, encode_fec_extension, encode_media_header,
};
use nesprotocol::v4::wire::{decode_envelope, encode_envelope, find_tlv, read_tlvs};
use nessession::{
    CapturedFrame, EncodeError, EncodedFrame, EncoderFactory, FrameEncoder, HostInput, HostOutput,
    HostSession,
};

/// The one window both clients watch.
const WINDOW: WindowId = 7;
const CLIENT_A: ClientId = 1;
const CLIENT_B: ClientId = 2;

/// Codec ids are opaque `u16`s on this wire. These two are the harness's names
/// for the streams it asks for.
const AV1: u16 = 1;
const H264: u16 = 2;

/// A payload prefix no control message contains. Scanning captured control
/// bytes for it is how the test proves media payload never took that path.
const MEDIA_MAGIC: &[u8] = b"NESFLOW-MEDIA-PAYLOAD";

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

fn captured(seq: u32) -> CapturedFrame {
    CapturedFrame {
        window: WINDOW,
        seq,
        width: 1920,
        height: 1080,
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
}

struct MockFactory {
    log: Rc<RefCell<FactoryLog>>,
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
        self.log.borrow_mut().created.push(CreatedEncoder {
            id,
            codec_id: profile.codec_id,
            window,
        });
        Ok(Box::new(MockEncoder {
            id,
            codec_id: profile.codec_id,
            log: Rc::clone(&self.log),
        }))
    }
}

struct MockEncoder {
    id: u64,
    codec_id: u16,
    log: Rc<RefCell<FactoryLog>>,
}

impl FrameEncoder for MockEncoder {
    fn encode(&mut self, frame: &CapturedFrame) -> Result<Vec<EncodedFrame>, EncodeError> {
        self.log.borrow_mut().encodes.push((self.id, frame.seq));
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
            .borrow_mut()
            .bitrate_calls
            .push((self.id, self.codec_id, kbps));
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

/// The host and the two client cores, wired together with bytes.
struct Loopback {
    host: HostSession,
    clients: BTreeMap<ClientId, ClientSession>,
    log: Rc<RefCell<FactoryLog>>,
    /// Every control envelope the harness put on a client connection.
    control_bytes: Vec<Vec<u8>>,
}

impl Loopback {
    fn new() -> Self {
        let log = Rc::new(RefCell::new(FactoryLog::default()));
        let mut host = HostSession::new(MockFactory {
            log: Rc::clone(&log),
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
        }
    }

    fn client(&mut self, id: ClientId) -> &mut ClientSession {
        self.clients.get_mut(&id).expect("client joined")
    }

    fn log(&self) -> std::cell::Ref<'_, FactoryLog> {
        self.log.borrow()
    }

    /// Join one client: handshake, catalog replay, then select window 7.
    fn join(&mut self, client: ClientId, codec_id: u16, bitrate_kbps: u32) {
        let profile = profile(codec_id, bitrate_kbps);
        self.clients
            .insert(client, ClientSession::new(profile.clone()));

        let outputs = self.host.handle(HostInput::Control {
            client,
            message: ControlMessage::Hello {
                version: WIRE_VERSION,
                features: 0,
                profile,
            },
        });
        let delivered = self.deliver_control(outputs);
        assert!(
            delivered.contains_key(&client),
            "the handshake must replay the catalog to its client"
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

    /// Translate a client's outbound control outputs into host inputs.
    fn send_client_outputs(
        &mut self,
        client: ClientId,
        outputs: Vec<ClientOutput>,
    ) -> Vec<HostOutput> {
        let mut host_outputs = Vec::new();
        for output in outputs {
            let message = match output {
                ClientOutput::Subscribe { window, profile } => {
                    ControlMessage::Subscribe { window, profile }
                }
                ClientOutput::Unsubscribe { window } => ControlMessage::Unsubscribe { window },
                ClientOutput::BitrateUpdate { window, kbps } => ControlMessage::BitrateUpdate {
                    window,
                    bitrate_kbps: kbps,
                },
                other => panic!("client emitted {other:?} on the control path"),
            };
            host_outputs.extend(self.host.handle(HostInput::Control { client, message }));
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
                        .expect("a control envelope decodes");
                    by_client.entry(client).or_default().extend(decoded);
                }
                HostOutput::Video { .. } | HostOutput::Audio { .. } => {
                    panic!("media was produced on a control-only step")
                }
            }
        }
        by_client
    }

    /// Put each host media datagram on its client's connection, and return
    /// what the client decoded.
    ///
    /// This is the transport: a datagram goes only to the client the host
    /// addressed it to, decoded as media and never as a control envelope.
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
                        .expect("a media datagram never fails the session");
                    by_client.entry(client).or_default().extend(decoded);
                }
                HostOutput::Control { .. } | HostOutput::Audio { .. } => {
                    panic!("only video datagrams are expected on the media step")
                }
            }
        }
        by_client
    }
}

/// A datagram the harness builds as B's FEC sender would: the real media
/// header, a real `FEC_EXT_TAG` extension area, then the payload.
fn protected_datagram(
    stream: StreamId,
    frame_seq: u32,
    packet_index: u16,
    packet_count: u16,
    fec: &FecParams,
    repair: bool,
    payload: &[u8],
) -> Vec<u8> {
    let mut extensions = Vec::new();
    encode_fec_extension(&mut extensions, fec);
    assert_eq!(extensions.len(), FEC_EXT_LEN);

    let header = MediaHeader {
        version: MEDIA_VERSION,
        kind: MediaKind::Video,
        flags: FLAG_KEYFRAME
            | FLAG_EXTENSION_PRESENT
            | if repair {
                FLAG_FEC_REPAIR
            } else {
                FLAG_FEC_DATA
            },
        reserved: 0,
        stream_id: stream,
        frame_seq,
        packet_index,
        packet_count,
        sent_us: 0,
        ext_len: extensions.len() as u16,
    };
    let mut datagram = Vec::with_capacity(24 + extensions.len() + payload.len());
    encode_media_header(&mut datagram, &header);
    datagram.extend_from_slice(&extensions);
    datagram.extend_from_slice(payload);
    datagram
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

#[test]
fn two_clients_decode_the_same_window_with_independent_sessions() {
    let mut loopback = Loopback::new();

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

    // ── Independent sessions ────────────────────────────────────────────
    assert_ne!(a.session_id, b.session_id, "one session per client");
    assert_ne!(a.stream_id, b.stream_id, "one media stream per client");
    assert_eq!(a.client, CLIENT_A);
    assert_eq!(b.client, CLIENT_B);
    assert_eq!(a.window, WINDOW);
    assert_eq!(b.window, WINDOW);
    assert_eq!(a.profile.codec_id, AV1);
    assert_eq!(b.profile.codec_id, H264);
    assert_eq!(loopback.host.session_count(), 2);
    assert_eq!(
        loopback.log().created,
        vec![
            CreatedEncoder {
                id: 1,
                codec_id: AV1,
                window: WINDOW
            },
            CreatedEncoder {
                id: 2,
                codec_id: H264,
                window: WINDOW
            },
        ],
        "the factory created one encoder per client, not one per window"
    );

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

    // ── Per-client bitrate isolation ────────────────────────────────────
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
    assert_eq!(b_after, b, "B's session is unchanged in every field");
    assert_eq!(a_after.session_id, a.session_id);
    assert_eq!(a_after.profile.codec_id, AV1);
    assert_eq!(
        loopback.log().bitrate_calls,
        vec![(1, AV1, 2_500)],
        "set_bitrate_kbps ran on A's encoder only"
    );

    // ── One frame, both clients, headers intact ─────────────────────────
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
    assert_eq!(encodes, vec![(1, 1), (2, 1)]);

    let mut delivered = loopback.deliver_media(outputs);
    let a_frames = received_frames(delivered.remove(&CLIENT_A).expect("A received its frame"));
    let b_frames = received_frames(delivered.remove(&CLIENT_B).expect("B received its frame"));
    assert!(delivered.is_empty());

    assert_eq!(a_frames.len(), 2, "two packets for A");
    assert_eq!(b_frames.len(), 2, "two packets for B");
    for (client, frames, stream, codec) in [
        (CLIENT_A, &a_frames, a.stream_id, AV1),
        (CLIENT_B, &b_frames, b.stream_id, H264),
    ] {
        for (index, frame) in frames.iter().enumerate() {
            assert_eq!(frame.window, WINDOW);
            assert_eq!(frame.stream, stream, "client {client}'s own stream");
            assert_eq!(frame.header.kind, MediaKind::Video);
            assert_eq!(frame.header.stream_id, stream);
            assert_eq!(frame.header.frame_seq, 0, "each session starts at 0");
            assert_eq!(frame.header.packet_index, index as u16);
            assert_eq!(frame.header.packet_count, 2);
            assert!(
                frame.header.is_keyframe(),
                "capture sequence 1 is a keyframe"
            );
            assert!(
                frame.extensions.is_empty(),
                "the host writes no extension yet; its ext_len is zero"
            );
            assert_eq!(
                frame.data,
                payload(codec, 1, index as u16),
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
    assert_ne!(a_frames[0].data, b_frames[0].data);

    // ── B's FEC group: one lost data shard, recovered ───────────────────
    let b_payloads: Vec<Vec<u8>> = b_frames.iter().map(|frame| frame.data.clone()).collect();
    let repair = encode_repair(&b_payloads, 1).expect("one repair shard");
    assert_eq!(repair.len(), 1);

    let mut shards: Vec<Option<Vec<u8>>> = vec![
        Some(b_payloads[0].clone()),
        None, // the lost data shard
        Some(repair[0].clone()),
    ];
    let rebuilt = recover(&mut shards, 2, 1).expect("one loss is recoverable");
    assert_eq!(rebuilt, 1, "exactly the lost data shard was rebuilt");
    assert_eq!(
        shards[1].as_ref(),
        Some(&b_payloads[1]),
        "the recovered shard is byte-identical to B's original packet"
    );

    // Snapshot A before B's protected frame: nothing here may touch it.
    let a_before_fec = loopback
        .host
        .session(CLIENT_A, WINDOW)
        .expect("A's session");
    let a_stream_before = loopback
        .client(CLIENT_A)
        .stream(a.stream_id)
        .cloned()
        .expect("A's stream state");
    let encodes_before = loopback.log().encodes.len();
    let bitrates_before = loopback.log().bitrate_calls.clone();

    // The sender that owns per-frame parity adds the extension and the repair
    // datagram. Do exactly that, and drop data shard 1 on the way.
    let fec = FecParams {
        scheme_id: FEC_SCHEME_RS,
        data_packets: 2,
        repair_packets: 1,
        group: 9,
    };
    let surviving = [
        protected_datagram(b.stream_id, 0, 0, 3, &fec, false, &b_payloads[0]),
        protected_datagram(b.stream_id, 0, 2, 3, &fec, true, &repair[0]),
    ];
    // The receiver rebuilds the lost shard from the group and hands it on as
    // the packet it originally was.
    let recovered_datagram = protected_datagram(
        b.stream_id,
        0,
        1,
        3,
        &fec,
        false,
        shards[1].as_deref().expect("the recovered data shard"),
    );

    let mut b_outputs = Vec::new();
    for datagram in surviving.into_iter().chain([recovered_datagram]) {
        b_outputs.extend(
            loopback
                .client(CLIENT_B)
                .handle(ClientInput::MediaDatagram(datagram))
                .expect("a protected datagram is media"),
        );
    }
    let protected = received_frames(b_outputs);
    assert_eq!(
        protected.len(),
        3,
        "two surviving packets and the rebuilt one reached B"
    );

    let data_frame = protected
        .iter()
        .find(|frame| frame.header.packet_index == 0)
        .expect("the surviving data packet");
    let recovered_frame = protected
        .iter()
        .find(|frame| frame.header.packet_index == 1)
        .expect("the recovered data packet");
    let repair_frame = protected
        .iter()
        .find(|frame| frame.header.packet_index == 2)
        .expect("the repair packet");

    assert_eq!(data_frame.data, b_payloads[0]);
    assert_eq!(
        recovered_frame.data, b_payloads[1],
        "the recovered shard reaches the client as B's original packet"
    );
    assert_eq!(repair_frame.data, repair[0]);
    assert!(!data_frame.header.is_repair());
    assert!(!recovered_frame.header.is_repair());
    assert!(repair_frame.header.is_repair());
    assert_eq!(data_frame.header.packet_count, 3, "K + R");
    assert_eq!(repair_frame.header.frame_seq, 0);

    for frame in &protected {
        // The extension area survived the client's media path byte for byte.
        assert_eq!(frame.extensions, {
            let mut expected = Vec::new();
            encode_fec_extension(&mut expected, &fec);
            expected
        });
        let tlvs = read_tlvs(&frame.extensions).expect("an extension TLV list");
        let value = find_tlv(&tlvs, FEC_EXT_TAG).expect("the FEC extension tag");
        assert_eq!(
            decode_fec_extension(value).expect("the FEC group parameters"),
            fec
        );
        assert_eq!(frame.stream, b.stream_id);
        assert_eq!(frame.window, WINDOW);
    }

    // ── A's stream is untouched by B's loss and repair ──────────────────
    assert_eq!(
        loopback.host.session(CLIENT_A, WINDOW),
        Some(a_before_fec),
        "B's FEC work changed nothing on A's session"
    );
    assert_eq!(
        loopback.client(CLIENT_A).stream(a.stream_id),
        Some(&a_stream_before),
        "A's routed stream is unchanged"
    );
    assert_eq!(loopback.log().encodes.len(), encodes_before);
    assert_eq!(loopback.log().bitrate_calls, bitrates_before);
    assert_eq!(
        loopback
            .host
            .session(CLIENT_B, WINDOW)
            .map(|s| s.bitrate_kbps),
        Some(5_000)
    );

    // ── No media bytes on the control path ──────────────────────────────
    assert!(!loopback.control_bytes.is_empty());
    let media_payloads: Vec<&Vec<u8>> = a_frames
        .iter()
        .chain(b_frames.iter())
        .map(|frame| &frame.data)
        .collect();
    for bytes in &loopback.control_bytes {
        let envelope = decode_envelope(bytes).expect("a well-formed control envelope");
        assert!(
            (0x0100..=0x01FF).contains(&envelope.kind),
            "control kind {:#06x} is in the control block",
            envelope.kind
        );
        for payload in &media_payloads {
            assert!(
                !contains(bytes, payload),
                "a media payload was carried inside a control envelope"
            );
        }
        assert!(
            !contains(bytes, MEDIA_MAGIC),
            "media magic bytes appeared in a control envelope"
        );
    }
    // And the media path really did carry those bytes, so the scan above is
    // not vacuous.
    for frame in &a_frames {
        assert!(frame.data.starts_with(MEDIA_MAGIC));
    }
}
