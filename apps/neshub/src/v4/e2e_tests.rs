//! The v4 layer-capture slice, end to end: one host, one client, one window.
//!
//! This module is the acceptance test Plan 2A was built for. It is deliberately
//! not a unit test with a fake peer: [`TestHost`] binds a real iroh endpoint,
//! serves it with the production [`V4Server`], and the client is the real
//! [`V4Client`] transport dialling that endpoint over [`ALPN_V4`]. What the test
//! replaces is only what cannot exist in a test process:
//!
//! * the `nescapture` layer process, whose bytes arrive here as an IPC
//!   datagram built by [`encode_ipc_frame`] and parsed by the production
//!   [`CaptureIngest`];
//! * the layer's Unix command socket, replaced by [`TestCaptureSink`], which
//!   records the commands the host sends and lets the test publish an encoded
//!   frame into the window's [`EncodedSlot`] directly.
//!
//! Everything between those two seams is production code: the same catalog, the
//! same session, the same packetisation, the same framing, the same transport.
//!
//! # What must be true
//!
//! * exactly one frame reaches the client for one published keyframe, and its
//!   payload is byte-identical to the bytes the host published;
//! * the media header carries the assigned stream, the capture's `sent_us`, the
//!   keyframe flag and a single-packet frame — not fields the host invented;
//! * a frame for another window is not routed to this client's window;
//! * a bitrate request reaches the host's command sink and nothing else: no
//!   profile change, no renegotiation, no media on the control stream;
//! * no control envelope ever carries media bytes — asserted on the wire by
//!   [`no_control_envelope_carries_media_bytes`], which reads every control
//!   frame the host writes while the media datagram arrives.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iroh::endpoint::{RecvStream, RelayMode, SendStream, presets};
use nesclient::NestriTicket;
use nesclient::v4::{ClientInput, V4Client, V4Event as ClientEvent};
use nesprotocol::v4::ALPN_V4;
use nesprotocol::v4::codec::CODEC_ID_H264;
use nesprotocol::v4::control::{
    AUDIO_LAYOUT_STEREO, ClientProfile, ControlMessage, DecodedControl, decode_control_message,
};
use nesprotocol::v4::ids::{StreamId, WIRE_VERSION, WindowId};
use nesprotocol::v4::media::{
    FLAG_KEYFRAME, MAX_MEDIA_PAYLOAD, MEDIA_VERSION, MediaHeader, MediaKind, decode_media_datagram,
    encode_media_header,
};
use nesprotocol::v4::wire::{
    MAX_CONTROL_FRAME_LEN, decode_control_frame, decode_envelope, encode_control_frame,
    encode_envelope,
};
use nesprotocol::{CODEC_H264, STREAM_VIDEO, encode_ipc_frame};
use nessession::EncodeError;
use tokio::sync::mpsc;

use super::capture::SYNTHETIC_WINDOW;
use super::capture_loop::CaptureIngest;
use super::encoded::{CaptureCommands, CaptureFormat, EncodedSlot, PreEncodedFactory};
use super::host::{V4Event, V4Host, V4HostConfig, V4Server};

/// The catalog's one window. Plan 2A has no compositor identity, so this is the
/// synthetic id the layer's frames are attributed to.
const WINDOW: WindowId = SYNTHETIC_WINDOW;

/// The layer's IPC timestamp for the published frame, in milliseconds.
///
/// It is not the frame sequence: [`CaptureIngest`] assigns that, and the test
/// checks the two do not get confused (`sent_us` is this times 1000).
const TIMESTAMP_MS: u32 = 1_234;

/// How long a client may take to bind, dial and open its control stream.
const CONNECT_LIMIT: Duration = Duration::from_secs(20);

/// How long the catalog, a subscription or a frame may take to arrive.
const ARRIVE_LIMIT: Duration = Duration::from_secs(10);

/// One poll of the client transport.
///
/// `V4Client::next` returns only media or a close; control is applied inside it.
/// A presentation loop therefore polls it under a timer, and so does this test.
/// `next` is documented cancel-safe (no socket write, no partial frame read), so
/// an elapsed tick means "nothing to show yet", never a lost frame.
const TICK: Duration = Duration::from_millis(20);

/// How long the client must stay silent after the one frame it was promised.
///
/// Long enough for the host's loop to have packetised anything it was going to
/// send, short enough not to dominate the test's runtime.
const QUIET: Duration = Duration::from_millis(300);

/// How long the raw client keeps reading the control stream after the frame
/// arrived, looking for a media leak.
///
/// A full second: the host handled the frame already, but a leak on a later
/// edge (a report, a replayed descriptor) is what this is for, and one second
/// costs nothing next to the session it is measuring.
const SCAN: Duration = Duration::from_secs(1);

/// The QUIC idle timeout both test endpoints use.
///
/// Above every wait in this file, so no wait can outlive the connection it is
/// waiting on: a timeout shorter than [`ARRIVE_LIMIT`] would turn a slow machine
/// into a "session closed" failure with no bearing on the code. Teardown does
/// not depend on it: the client closes its endpoint on purpose
/// ([`V4Client::close`]), so the host reaps the session in milliseconds rather
/// than at this timeout.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// The transport configuration for both test endpoints.
fn transport() -> iroh::endpoint::QuicTransportConfig {
    iroh::endpoint::QuicTransportConfig::builder()
        .max_idle_timeout(Some(
            IDLE_TIMEOUT.try_into().expect("a valid QUIC idle timeout"),
        ))
        .build()
}

/// A payload that is unmistakable in a byte search and fits one datagram.
///
/// Under the wire's `MAX_MEDIA_PAYLOAD` on purpose: one encoded packet, so
/// "the client received exactly one frame" is about routing, not about
/// splitting. The bytes are seeded so the pattern does not occur in a TLV list
/// or a descriptor.
fn payload(seed: u8) -> Vec<u8> {
    (0..600u16)
        .map(|i| {
            seed.wrapping_add((i as u8).wrapping_mul(37))
                .wrapping_add(11)
        })
        .collect()
}

/// One complete media datagram for `stream`, header included.
///
/// Built with the wire's own encoder, so a hand-made datagram is framed exactly
/// like one the host sends: header, then payload.
fn media_datagram(stream: StreamId, data: Vec<u8>) -> Vec<u8> {
    let header = MediaHeader {
        version: MEDIA_VERSION,
        kind: MediaKind::Video,
        flags: FLAG_KEYFRAME,
        reserved: 0,
        stream_id: stream,
        frame_seq: 0,
        packet_index: 0,
        packet_count: 1,
        sent_us: 1,
        ext_len: 0,
    };
    let mut bytes = Vec::new();
    encode_media_header(&mut bytes, &header);
    bytes.extend_from_slice(&data);
    bytes
}

fn config() -> V4HostConfig {
    V4HostConfig {
        window: WINDOW,
        width: 1920,
        height: 1080,
        fps: 60,
        codec_id: CODEC_ID_H264,
    }
}

/// What the test client asked the host for.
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

/// One command the host sent the layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Keyframe,
    Bitrate(u32),
}

/// The host's command sink for the in-process test host.
///
/// The production sink is [`super::capture_loop::DatagramCommands`], which sends
/// `nescapture` the same datagrams the v2 stack sends. A test process has no
/// layer to command, so this implements the same [`CaptureCommands`] trait and
/// records what the host asked for. The trait is the whole seam: replacing the
/// implementation changes where the bytes go, never whether the host sends them.
#[derive(Default)]
struct TestCaptureSink {
    seen: Arc<Mutex<Vec<Command>>>,
}

impl TestCaptureSink {
    /// A sink and a handle the test can assert through.
    ///
    /// The handle is separate so the sink can move into the [`PreEncodedFactory`]
    /// while the test keeps reading it.
    fn new() -> (Self, SinkHandle) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                seen: Arc::clone(&seen),
            },
            SinkHandle { seen },
        )
    }
}

impl CaptureCommands for TestCaptureSink {
    fn request_keyframe(&self) -> Result<(), EncodeError> {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Command::Keyframe);
        Ok(())
    }

    fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError> {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Command::Bitrate(kbps));
        Ok(())
    }
}

/// The test's view of [`TestCaptureSink`].
#[derive(Clone)]
struct SinkHandle {
    seen: Arc<Mutex<Vec<Command>>>,
}

impl SinkHandle {
    fn seen(&self) -> Vec<Command> {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Wait until the host has sent `command`, or the deadline passes.
    async fn wait_for(&self, command: Command, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if self.seen().contains(&command) {
                return true;
            }
            tokio::time::sleep(TICK).await;
        }
        false
    }
}

/// A real host endpoint serving the one synthetic window.
///
/// `server` is not spawned: [`nessession::HostSession`] holds a boxed encoder
/// factory, which is deliberately not `Send` because encoders may borrow
/// thread-local GPU state. The client and the server therefore share one task
/// through `tokio::join!`.
struct TestHost {
    server: V4Server,
    /// A clone of the host endpoint, used to stop `run`: the host now accepts
    /// clients forever, so the end of a test's client work must be signalled by
    /// closing the endpoint rather than by the server returning.
    closer: iroh::Endpoint,
    events: mpsc::Sender<V4Event>,
    slot: EncodedSlot,
    sink: SinkHandle,
    addr: iroh::EndpointAddr,
}

/// Bind a host endpoint on a local address and wire the production host to it.
async fn start_host() -> TestHost {
    let endpoint = iroh::Endpoint::builder(presets::Minimal)
        .alpns(vec![ALPN_V4.to_vec()])
        .relay_mode(RelayMode::Disabled)
        .transport_config(transport())
        .bind()
        .await
        .expect("an in-process host endpoint");

    let (sink, handle) = TestCaptureSink::new();
    let factory = PreEncodedFactory::new(
        WINDOW,
        CODEC_ID_H264,
        CaptureFormat {
            width: 1920,
            height: 1080,
            fps: 60,
            bit_depth: 8,
            chroma: 0,
        },
        sink,
    );
    let slot = factory
        .slot(WINDOW)
        .expect("the factory captures the synthetic window");
    let (events, events_rx) = mpsc::channel(8);
    let host = V4Host::new(factory, config());

    TestHost {
        addr: endpoint.addr(),
        closer: endpoint.clone(),
        server: V4Server::new(endpoint, host, events_rx),
        events,
        slot,
        sink: handle,
    }
}

/// One frame the client's presentation actually received.
#[derive(Debug, Clone)]
struct Delivered {
    stream: StreamId,
    header: MediaHeader,
    extensions: Vec<u8>,
    data: Vec<u8>,
}

/// Poll the client once. Panics on anything that is not "no media yet".
///
/// An audio event or a close before the test says so is a real failure: Plan 2A
/// carries no audio, and the host must not end the session mid-stream.
async fn tick(client: &mut V4Client, delivered: &mut Vec<Delivered>) {
    match tokio::time::timeout(TICK, client.next()).await {
        Ok(Ok(ClientEvent::Frame {
            stream,
            header,
            extensions,
            data,
            ..
        })) => delivered.push(Delivered {
            stream,
            header,
            extensions,
            data,
        }),
        Ok(Ok(ClientEvent::Audio { stream, .. })) => {
            panic!("Plan 2A carries no audio, but stream {stream} delivered some")
        }
        // Catalog changes are metadata, not media. 2A's single synthetic
        // window announces itself here; the test observes the catalog through
        // the session, not through this delivery list.
        Ok(Ok(ClientEvent::Catalog(_))) => {}
        // Plan 2A has no lease or input conversation.
        Ok(Ok(ClientEvent::Control(_))) => {}
        Ok(Ok(ClientEvent::Refused(status))) => panic!(
            "the v4 host refused the session while the test was waiting for media: {} {}",
            status.refusal.code(),
            status.message
        ),
        Ok(Ok(ClientEvent::Closed)) => {
            panic!("the v4 session closed while the test was still waiting for media")
        }
        Ok(Err(error)) => panic!("the v4 client transport failed: {error:#}"),
        Err(_) => {}
    }
}

/// Poll until `done` holds, or fail with `what` after `limit`.
async fn pump_until(
    client: &mut V4Client,
    delivered: &mut Vec<Delivered>,
    limit: Duration,
    what: &str,
    done: fn(&V4Client) -> bool,
) {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if done(client) {
            return;
        }
        tick(client, delivered).await;
    }
    panic!("timed out after {limit:?} waiting for {what}");
}

/// Poll until `delivered` holds `count` frames, or fail with `what`.
async fn pump_until_frames(
    client: &mut V4Client,
    delivered: &mut Vec<Delivered>,
    count: usize,
    limit: Duration,
    what: &str,
) {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if delivered.len() >= count {
            return;
        }
        tick(client, delivered).await;
    }
    panic!(
        "timed out after {limit:?} waiting for {what}; the client received {} frame(s)",
        delivered.len()
    );
}

/// Keep polling for `quiet`, then insist nothing more arrived.
async fn expect_quiet(
    client: &mut V4Client,
    delivered: &mut Vec<Delivered>,
    expected: usize,
    what: &str,
) {
    let deadline = Instant::now() + QUIET;
    while Instant::now() < deadline {
        tick(client, delivered).await;
    }
    assert_eq!(
        delivered.len(),
        expected,
        "{what}: the client received {} frame(s), expected {expected}",
        delivered.len()
    );
}

/// The one frame a real client receives over a real v4 connection.
///
/// Run: `cargo test -p neshub v4::e2e_tests`
#[tokio::test]
async fn one_client_receives_one_window_over_v4_iroh() {
    let TestHost {
        server,
        closer,
        events,
        slot: _slot,
        sink,
        addr,
    } = start_host().await;
    let ticket = NestriTicket::new(addr, "v4-e2e".to_owned());

    let client_work = async {
        // Both ends are in this process, so the client endpoint is minimal and
        // relay-disabled: the connection, ALPN, control stream and handshake are
        // the production ones, with no relay or discovery service to reach
        // first.
        let client_endpoint = iroh::Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .transport_config(transport())
            .bind()
            .await
            .expect("an in-process client endpoint");
        let mut client = tokio::time::timeout(
            CONNECT_LIMIT,
            V4Client::connect_with(client_endpoint, &ticket, profile()),
        )
        .await
        .expect("the client dials the host within the limit")
        .expect("a v4 connection and an accepted hello");

        // The run loop reads the catalog first, then selects. Catalog handling
        // never subscribes by itself, so the subscription is sent only after
        // the window is known.
        let mut delivered = Vec::new();
        pump_until(
            &mut client,
            &mut delivered,
            ARRIVE_LIMIT,
            "the catalog replay",
            |client| client.session.catalog().contains(WINDOW),
        )
        .await;
        let selected = client.session.select(WINDOW);
        client.send(selected).await.expect("control writes");

        // Catalog → Subscribe → StreamAssigned, all driven by polling the
        // transport as a presentation loop would.
        pump_until(
            &mut client,
            &mut delivered,
            ARRIVE_LIMIT,
            "the assigned stream",
            |client| {
                client
                    .session
                    .subscription(WINDOW)
                    .and_then(|subscription| subscription.stream)
                    .is_some()
            },
        )
        .await;

        let stream = client
            .session
            .subscription(WINDOW)
            .and_then(|subscription| subscription.stream)
            .expect("the pump returned only once a stream was assigned");
        assert!(
            delivered.is_empty(),
            "a subscription produces no media before a frame is captured"
        );

        // The catalog is the host's description of the window, not the
        // client's guess.
        let opened = client
            .session
            .catalog()
            .get(WINDOW)
            .expect("the host advertised the synthetic window");
        assert_eq!(opened.width, 1920);
        assert_eq!(opened.height, 1080);

        // The session was born asking the layer for a keyframe, exactly as the
        // production path does, and the test sink is what heard it.
        assert!(
            sink.wait_for(Command::Keyframe, ARRIVE_LIMIT).await,
            "the subscription asked the layer for a keyframe"
        );

        // One layer frame: a real IPC datagram, parsed by the production
        // ingest, published into the window's slot.
        let frame_bytes = payload(0x41);
        let ipc = encode_ipc_frame(
            STREAM_VIDEO,
            CODEC_H264,
            FLAG_KEYFRAME,
            TIMESTAMP_MS,
            1920,
            1080,
            &frame_bytes,
        );
        let event = CaptureIngest::new(CODEC_ID_H264)
            .ingest(&ipc)
            .expect("a well-formed H.264 layer frame");
        let V4Event::Frame {
            captured,
            encoded,
            codec_id,
        } = event
        else {
            panic!("a captured frame is a frame event");
        };
        assert_eq!(captured.window, WINDOW);
        assert_eq!(captured.sent_us, u64::from(TIMESTAMP_MS) * 1_000);
        assert_eq!(
            encoded.data,
            vec![frame_bytes.clone()],
            "one frame under the payload budget is one packet"
        );
        assert!(encoded.keyframe, "the layer marked it a keyframe");
        assert_eq!(codec_id, CODEC_ID_H264);

        // Publish through the host, exactly as the capture loop does: the test
        // sends the event and `V4Host::on_frame` publishes it into the slot.
        // Publishing here as well would hide a host that stopped publishing.
        let published = encoded.clone();
        events
            .send(V4Event::Frame {
                captured: captured.clone(),
                encoded,
                codec_id,
            })
            .await
            .expect("the host loop is still running");

        pump_until_frames(
            &mut client,
            &mut delivered,
            1,
            ARRIVE_LIMIT,
            "the published frame",
        )
        .await;

        let frame = delivered[0].clone();
        assert_eq!(
            frame.data, frame_bytes,
            "the client received the published bytes, byte for byte"
        );
        assert_eq!(
            frame.data, published.data[0],
            "and those are the bytes the host published into the slot"
        );
        assert_eq!(
            frame.header.kind,
            MediaKind::Video,
            "window media is video, never the audio mix"
        );
        assert!(
            frame.header.is_keyframe(),
            "the keyframe flag the layer set survives the wire"
        );
        assert_eq!(
            frame.header.frame_seq, 0,
            "frame_seq is the session's counter for the stream, not the capture's sequence; \
             this is the first frame the session sent"
        );
        assert_eq!(frame.header.packet_index, 0, "its only packet");
        assert_eq!(
            frame.header.packet_count, 1,
            "one encoded packet, one datagram"
        );
        assert_eq!(
            frame.header.sent_us, captured.sent_us,
            "the capture timestamp is carried, not invented by the host"
        );
        assert!(
            frame.extensions.is_empty(),
            "Plan 2A sends no per-frame FEC extension"
        );
        assert_eq!(
            frame.stream, stream,
            "the datagram named the one stream this client was assigned"
        );
        assert_eq!(
            client
                .session
                .stream(stream)
                .map(|state| (state.datagrams, state.bytes, state.frames)),
            Some((1, frame_bytes.len() as u64, 1)),
            "the media arrived as exactly one datagram carrying exactly these bytes"
        );

        // Two windows are what a routing assertion needs, and Plan 2A has one.
        // What *is* observable here is the catalog the client accepted: a host
        // that advertised a second window would show it, and every later
        // assertion about "the one window" would be a lie.
        assert_eq!(
            client.session.catalog().len(),
            1,
            "the host advertised exactly one window"
        );

        // A datagram for a stream nobody assigned must be ignored by the client
        // core, not shown: that is the client's half of routing, and unlike a
        // second window it can be injected here. It is fed to the session the
        // same way the transport feeds a datagram it read off the wire.
        let stray = media_datagram(stream.wrapping_add(1), payload(0x7E));
        let before_ignored = client.session.ignored_media_datagrams();
        let produced = client
            .session
            .handle(ClientInput::MediaDatagram(stray))
            .expect("a well-formed datagram for an unknown stream is not an error")
            .outputs;
        assert!(
            produced.is_empty(),
            "an unassigned stream produces no output, control or media"
        );
        assert_eq!(
            client.session.ignored_media_datagrams(),
            before_ignored + 1,
            "the client counted the unknown-stream datagram as ignored"
        );

        // Exactly one frame: the published one. The ignored datagram must not
        // appear, and the host must not repeat the good one.
        expect_quiet(
            &mut client,
            &mut delivered,
            1,
            "an unknown-stream datagram is ignored, and one frame stays one frame",
        )
        .await;

        // A bitrate request is the only thing a client may change after
        // negotiation. It must reach the layer's command sink and nothing else.
        let before = client
            .session
            .subscription(WINDOW)
            .expect("the subscription is still held")
            .profile
            .clone();
        let request = client.session.request_bitrate(WINDOW, 2_500);
        assert_eq!(request.len(), 1, "one request, one control message");
        client.send(request).await.expect("the request is written");
        assert!(
            sink.wait_for(Command::Bitrate(2_500), ARRIVE_LIMIT).await,
            "the bitrate target reached the host's layer command sink"
        );

        // Nothing else heard it: no second bitrate, no extra keyframe, no
        // renegotiation, and no media was produced by the request.
        assert_eq!(
            sink.seen(),
            vec![Command::Keyframe, Command::Bitrate(2_500)],
            "the command sink saw the subscription's keyframe and the one bitrate target"
        );
        let after = client
            .session
            .subscription(WINDOW)
            .expect("the subscription is still held")
            .profile
            .clone();
        assert_eq!(
            before, after,
            "a bitrate change never changes the negotiated profile"
        );
        assert_eq!(after.codec_id, CODEC_ID_H264);
        assert_eq!((after.width, after.height, after.fps), (1920, 1080, 60));
        expect_quiet(
            &mut client,
            &mut delivered,
            1,
            "a bitrate request produces no media",
        )
        .await;

        // End the session the way a client that is leaving should: send the
        // application close and drain the endpoint. The host's loop must end its
        // session and return to `accept`, not keep serving a peer that is gone.
        client.close().await;
        // Nothing else will dial, so the test is what stops the accept loop.
        closer.close().await;
    };

    let (server_result, ()) = tokio::time::timeout(Duration::from_secs(40), async {
        tokio::join!(server.run(), client_work)
    })
    .await
    .expect("the session finished within the limit");
    server_result.expect("the host served its one client to a clean end");
}

/// A frame larger than one datagram is split by the host, arrives as several
/// indexed datagrams, and the client's own reassembler puts it back together.
///
/// The single-packet test above proves routing and the media header. This one
/// proves the other half of the wire contract: `packet_index`/`packet_count`
/// describe the split, and `nesvideo`'s [`nesvideo::v4::FrameAssembler`] — the
/// exact code the client runs — rebuilds the access unit byte for byte. The
/// datagrams are fed to it out of order on purpose; QUIC datagrams are not
/// ordered and the reassembler exists because of that.
#[tokio::test]
async fn a_multi_datagram_frame_arrives_with_indices_and_reassembles() {
    let TestHost {
        server,
        closer,
        events,
        slot: _slot,
        sink: _sink,
        addr,
    } = start_host().await;
    let ticket = NestriTicket::new(addr, "v4-e2e-multi".to_owned());

    let client_work = async {
        let client_endpoint = iroh::Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .transport_config(transport())
            .bind()
            .await
            .expect("an in-process client endpoint");
        let mut client = tokio::time::timeout(
            CONNECT_LIMIT,
            V4Client::connect_with(client_endpoint, &ticket, profile()),
        )
        .await
        .expect("the client dials the host within the limit")
        .expect("a v4 connection and an accepted hello");

        let mut delivered = Vec::new();
        pump_until(
            &mut client,
            &mut delivered,
            ARRIVE_LIMIT,
            "the catalog replay",
            |client| client.session.catalog().contains(WINDOW),
        )
        .await;
        let selected = client.session.select(WINDOW);
        client.send(selected).await.expect("control writes");
        pump_until(
            &mut client,
            &mut delivered,
            ARRIVE_LIMIT,
            "the assigned stream",
            |client| {
                client
                    .session
                    .subscription(WINDOW)
                    .and_then(|subscription| subscription.stream)
                    .is_some()
            },
        )
        .await;
        let stream = client
            .session
            .subscription(WINDOW)
            .and_then(|subscription| subscription.stream)
            .expect("the pump returned only once a stream was assigned");

        // Three datagrams: two full payloads and a tail. The bytes are seeded
        // so a search for them in a control frame would be unmistakable.
        let frame_bytes: Vec<u8> = (0..(MAX_MEDIA_PAYLOAD * 2 + 517))
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(0xC3))
            .collect();
        let ipc = encode_ipc_frame(
            STREAM_VIDEO,
            CODEC_H264,
            FLAG_KEYFRAME,
            TIMESTAMP_MS,
            1920,
            1080,
            &frame_bytes,
        );
        let V4Event::Frame {
            captured,
            encoded,
            codec_id,
        } = CaptureIngest::new(CODEC_ID_H264)
            .ingest(&ipc)
            .expect("a well-formed H.264 layer frame")
        else {
            panic!("a captured frame is a frame event");
        };
        let expected_packets = encoded.data.len();
        assert_eq!(
            expected_packets,
            3,
            "a payload over two budgets is three packets: {} bytes of {MAX_MEDIA_PAYLOAD}",
            frame_bytes.len()
        );
        events
            .send(V4Event::Frame {
                captured,
                encoded,
                codec_id,
            })
            .await
            .expect("the host loop is still running");

        pump_until_frames(
            &mut client,
            &mut delivered,
            expected_packets,
            ARRIVE_LIMIT,
            "every datagram of the split frame",
        )
        .await;

        // The header describes the split honestly: one frame sequence, indices
        // 0..N, and a count that matches the number of datagrams.
        let frame_seq = delivered[0].header.frame_seq;
        let mut indices: Vec<u16> = Vec::new();
        for datagram in &delivered {
            assert_eq!(
                datagram.header.frame_seq, frame_seq,
                "every datagram belongs to the same access unit"
            );
            assert_eq!(
                datagram.header.packet_count, expected_packets as u16,
                "the header counts the packets of the whole frame"
            );
            assert_eq!(datagram.stream, stream);
            assert!(datagram.header.is_keyframe());
            indices.push(datagram.header.packet_index);
        }
        indices.sort_unstable();
        assert_eq!(
            indices,
            (0..expected_packets as u16).collect::<Vec<_>>(),
            "the datagrams carry every packet index exactly once"
        );
        assert_eq!(
            client
                .session
                .stream(stream)
                .map(|state| (state.datagrams, state.bytes, state.frames)),
            Some((expected_packets as u64, frame_bytes.len() as u64, 1)),
            "the client counted three datagrams of one frame, not three frames"
        );

        // The client's own reassembler, fed newest-first, rebuilds the exact
        // bytes the layer encoded — the split and the join agree on the seam.
        let mut assembler = nesvideo::v4::FrameAssembler::default();
        let mut assembled = None;
        for datagram in delivered.iter().rev() {
            if let Some(unit) = assembler.push(&datagram.header, &datagram.data) {
                assert!(assembled.is_none(), "one frame must complete exactly once");
                assembled = Some(unit);
            }
        }
        assert_eq!(
            assembled.as_deref(),
            Some(frame_bytes.as_slice()),
            "the datagrams reassemble to the encoded access unit, byte for byte"
        );

        client.close().await;
        closer.close().await;
    };

    let (server_result, ()) = tokio::time::timeout(Duration::from_secs(40), async {
        tokio::join!(server.run(), client_work)
    })
    .await
    .expect("the session finished within the limit");
    server_result.expect("the host served its one client to a clean end");
}

/// A client-originated keyframe request reaches the layer exactly once.
///
/// The subscription itself asks for a keyframe, so the test establishes that
/// baseline first and then asserts that the client's `RequestKeyframe` adds
/// exactly one more command — not zero (dropped) and not two (duplicated on the
/// way through the session and the encoder adapter).
#[tokio::test]
async fn a_client_request_keyframe_reaches_the_command_sink_once() {
    let TestHost {
        server,
        closer,
        events: _events,
        slot: _slot,
        sink,
        addr,
    } = start_host().await;
    let ticket = NestriTicket::new(addr, "v4-e2e-keyframe".to_owned());

    let client_work = async {
        let client_endpoint = iroh::Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .transport_config(transport())
            .bind()
            .await
            .expect("an in-process client endpoint");
        let mut client = tokio::time::timeout(
            CONNECT_LIMIT,
            V4Client::connect_with(client_endpoint, &ticket, profile()),
        )
        .await
        .expect("the client dials the host within the limit")
        .expect("a v4 connection and an accepted hello");

        let mut delivered = Vec::new();
        pump_until(
            &mut client,
            &mut delivered,
            ARRIVE_LIMIT,
            "the catalog replay",
            |client| client.session.catalog().contains(WINDOW),
        )
        .await;
        let selected = client.session.select(WINDOW);
        client.send(selected).await.expect("control writes");
        pump_until(
            &mut client,
            &mut delivered,
            ARRIVE_LIMIT,
            "the assigned stream",
            |client| {
                client
                    .session
                    .subscription(WINDOW)
                    .and_then(|subscription| subscription.stream)
                    .is_some()
            },
        )
        .await;

        // The subscription asked the layer for a keyframe before any frame
        // existed. That one is the baseline, not the thing under test.
        assert!(
            sink.wait_for(Command::Keyframe, ARRIVE_LIMIT).await,
            "the subscription asked the layer for a keyframe"
        );
        assert_eq!(
            sink.seen(),
            vec![Command::Keyframe],
            "one subscription, one initial keyframe request"
        );

        let request = client.session.request_keyframe(WINDOW);
        assert_eq!(
            request.len(),
            1,
            "a request naming an assigned stream is one control message"
        );
        client.send(request).await.expect("the request is written");

        let deadline = Instant::now() + ARRIVE_LIMIT;
        while sink.seen().len() < 2 && Instant::now() < deadline {
            tokio::time::sleep(TICK).await;
        }
        assert_eq!(
            sink.seen(),
            vec![Command::Keyframe, Command::Keyframe],
            "exactly one additional keyframe request reached the layer, and nothing else"
        );

        // A request is control, not media: it must not make the host send a
        // frame of its own, and it must not change the bitrate target.
        expect_quiet(
            &mut client,
            &mut delivered,
            0,
            "a keyframe request produces no media and no bitrate command",
        )
        .await;
        assert!(
            !sink
                .seen()
                .iter()
                .any(|command| matches!(command, Command::Bitrate(_))),
            "the request did not touch the bitrate target"
        );

        client.close().await;
        closer.close().await;
    };

    let (server_result, ()) = tokio::time::timeout(Duration::from_secs(40), async {
        tokio::join!(server.run(), client_work)
    })
    .await
    .expect("the session finished within the limit");
    server_result.expect("the host served its one client to a clean end");
}

/// No control envelope ever carries media bytes.
///
/// The transport test above proves the client received the frame as a datagram,
/// but `V4Client` applies control internally, so it cannot show what the control
/// stream carried. This test reads the wire instead: a raw iroh client performs
/// the same handshake, subscribes, and every control frame the host writes is
/// kept and searched for the media payload while the datagram path delivers it.
#[tokio::test]
async fn no_control_envelope_carries_media_bytes() {
    let TestHost {
        server,
        closer,
        events,
        slot: _slot,
        sink: _sink,
        addr,
    } = start_host().await;
    let client_endpoint = iroh::Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .transport_config(transport())
        .bind()
        .await
        .expect("an in-process client endpoint");

    let client_work = async {
        let connection =
            tokio::time::timeout(CONNECT_LIMIT, client_endpoint.connect(addr, ALPN_V4))
                .await
                .expect("the raw client dials within the limit")
                .expect("a v4 connection");
        let (mut send, mut recv) = tokio::time::timeout(CONNECT_LIMIT, connection.open_bi())
            .await
            .expect("the control stream opens")
            .expect("a control stream");

        let mut control = ControlReader::default();

        // Hello, written first: the host accepts the stream only once its first
        // byte arrives.
        write_frame(&mut send, &hello()).await;
        let opened = control.next(&mut recv).await;
        assert!(
            matches!(decode(&opened), ControlMessage::WindowOpened(info) if info.id == WINDOW),
            "the handshake is answered with the one catalog entry"
        );

        write_frame(&mut send, &subscribe()).await;
        let assigned = control.next(&mut recv).await;
        let ControlMessage::StreamAssigned { stream, .. } = decode(&assigned) else {
            panic!("the subscription is answered with a stream assignment");
        };

        // Publish one keyframe exactly as the production capture path would.
        let frame_bytes = payload(0x5B);
        let ipc = encode_ipc_frame(
            STREAM_VIDEO,
            CODEC_H264,
            FLAG_KEYFRAME,
            TIMESTAMP_MS,
            1920,
            1080,
            &frame_bytes,
        );
        let V4Event::Frame {
            captured,
            encoded,
            codec_id,
        } = CaptureIngest::new(CODEC_ID_H264)
            .ingest(&ipc)
            .expect("a well-formed H.264 layer frame")
        else {
            panic!("a captured frame is a frame event");
        };
        events
            .send(V4Event::Frame {
                captured,
                encoded,
                codec_id,
            })
            .await
            .expect("the host loop is still running");

        let datagram = tokio::time::timeout(ARRIVE_LIMIT, connection.read_datagram())
            .await
            .expect("the media datagram arrives")
            .expect("a datagram");
        let parsed = decode_media_datagram(&datagram).expect("the datagram is a media packet");
        assert_eq!(parsed.header.stream_id, stream);
        assert_eq!(
            parsed.payload, frame_bytes,
            "the datagram carries the published bytes"
        );

        // The two paths are disjoint in both directions: the media datagram
        // must not be readable as a control frame at all. Its first four bytes
        // are the media header, so a reader that mistook it for the control
        // stream would see a length no envelope has.
        assert!(
            decode_control_frame(&datagram).is_err(),
            "a media datagram is not a [len][envelope] control frame"
        );
        assert!(
            decode_envelope(&datagram).is_err(),
            "a media datagram is not a control envelope"
        );

        // Give the host's loop time to write anything it was going to write on
        // the control stream, and read it. A full second, not a token poll: a
        // leak that only appears once the host has handled the frame must also
        // be caught. Any frame that did arrive is still searched below, so a
        // media leak would fail the assertion rather than go unread.
        let deadline = Instant::now() + SCAN;
        while Instant::now() < deadline {
            let _ =
                tokio::time::timeout(Duration::from_millis(20), control.try_next(&mut recv)).await;
        }

        assert!(
            !control.frames.is_empty(),
            "the session wrote its catalog and assignment on the control stream"
        );
        for frame in &control.frames {
            assert!(
                !contains(frame, &frame_bytes),
                "a control frame contains the media payload: media must never travel \
                 on the reliable stream"
            );
            // Belt and braces: every frame is a control envelope, not a media
            // header that was wrapped in one.
            let envelope = decode_envelope(frame).expect("every control frame is an envelope");
            assert!(
                matches!(
                    decode_control_message(&envelope),
                    Ok(DecodedControl::Message(_))
                ),
                "control kind {:#06x} is not a control message",
                envelope.kind
            );
        }

        send.finish().expect("close the control stream");
        connection.close(0u32.into(), b"raw client done");
        drop(connection);
        client_endpoint.close().await;
        closer.close().await;
    };

    let (server_result, ()) = tokio::time::timeout(Duration::from_secs(40), async {
        tokio::join!(server.run(), client_work)
    })
    .await
    .expect("the session finished within the limit");
    server_result.expect("the host served its one client to a clean end");
}

/// A raw control-stream reader: `[u32 LE length][envelope]`, prefix stripped.
///
/// It reads with `read_chunk` into a buffer rather than `read_exact`, so a
/// cancelled read loses nothing: the bytes stay in the stream and the next read
/// finds them. That is what makes the quiet-window loop above safe.
#[derive(Default)]
struct ControlReader {
    buffer: Vec<u8>,
    frames: Vec<Vec<u8>>,
}

impl ControlReader {
    /// The next whole envelope, reading until one arrives.
    async fn next(&mut self, recv: &mut RecvStream) -> Vec<u8> {
        loop {
            if let Some(envelope) = self.drain() {
                return envelope;
            }
            let chunk = recv
                .read_chunk(MAX_CONTROL_FRAME_LEN)
                .await
                .expect("the control stream is readable")
                .expect("the host has not finished the control stream");
            self.buffer.extend_from_slice(&chunk);
        }
    }

    /// The next whole envelope, or `None` if the buffer does not hold one yet.
    async fn try_next(&mut self, recv: &mut RecvStream) -> Option<Vec<u8>> {
        if let Some(envelope) = self.drain() {
            return Some(envelope);
        }
        let chunk = recv.read_chunk(MAX_CONTROL_FRAME_LEN).await.ok()??;
        self.buffer.extend_from_slice(&chunk);
        self.drain()
    }

    fn drain(&mut self) -> Option<Vec<u8>> {
        let (envelope, consumed) = decode_control_frame(&self.buffer).ok()?;
        let envelope = envelope.to_vec();
        self.buffer.drain(..consumed);
        // Every frame read is kept: the point of this reader is to be able to
        // search everything the host wrote on the reliable stream.
        self.frames.push(envelope.clone());
        Some(envelope)
    }
}

/// One `[u32 LE length][envelope]` frame on the wire.
async fn write_frame(send: &mut SendStream, envelope: &[u8]) {
    let mut frame = Vec::new();
    encode_control_frame(&mut frame, envelope).expect("the envelope frames");
    send.write_all(&frame)
        .await
        .expect("the control frame is written");
}

fn hello() -> Vec<u8> {
    envelope(&ControlMessage::Hello {
        version: WIRE_VERSION,
        features: 0,
        profile: profile(),
    })
}

fn subscribe() -> Vec<u8> {
    envelope(&ControlMessage::Subscribe {
        window: WINDOW,
        profile: profile(),
    })
}

fn envelope(message: &ControlMessage) -> Vec<u8> {
    let envelope = message
        .encode()
        .expect("the message is one this build writes");
    let mut bytes = Vec::new();
    encode_envelope(&mut bytes, &envelope).expect("the envelope encodes");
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

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// `V4Client::connect_with` uses the endpoint the caller built.
///
/// The production constructor binds `presets::N0`, which homes on a relay and
/// runs discovery. Both are wrong for a LAN-only deployment and for a test with
/// both ends in one process, so the caller may supply its own endpoint. This is
/// the direct test of that constructor: a minimal, relay-disabled endpoint with
/// a caller-chosen idle timeout reaches the host, completes the handshake and
/// receives the catalog, and closing it ends the host's session.
#[tokio::test]
async fn connect_with_uses_the_callers_endpoint() {
    let TestHost {
        server,
        closer,
        events: _events,
        slot: _slot,
        sink: _sink,
        addr,
    } = start_host().await;
    let ticket = NestriTicket::new(addr, "v4-connect-with".to_owned());

    let client_work = async {
        let client_endpoint = iroh::Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .transport_config(transport())
            .bind()
            .await
            .expect("a caller-configured endpoint");
        let mut client = tokio::time::timeout(
            CONNECT_LIMIT,
            V4Client::connect_with(client_endpoint, &ticket, profile()),
        )
        .await
        .expect("the caller's endpoint dials within the limit")
        .expect("a v4 connection and an accepted hello");

        let mut delivered = Vec::new();
        pump_until(
            &mut client,
            &mut delivered,
            ARRIVE_LIMIT,
            "the catalog replay",
            |client| client.session.catalog().contains(WINDOW),
        )
        .await;
        assert_eq!(
            client.session.catalog().len(),
            1,
            "the handshake over the caller's endpoint is answered"
        );
        client.close().await;
        closer.close().await;
    };

    let (server_result, ()) = tokio::time::timeout(Duration::from_secs(40), async {
        tokio::join!(server.run(), client_work)
    })
    .await
    .expect("the session finished within the limit");
    server_result.expect("the host served the caller's endpoint to a clean end");
}
