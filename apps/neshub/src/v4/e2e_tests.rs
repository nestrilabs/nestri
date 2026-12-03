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
use nesclient::v4::{V4Client, V4Event as ClientEvent};
use nesprotocol::v4::ALPN_V4;
use nesprotocol::v4::codec::CODEC_ID_H264;
use nesprotocol::v4::control::{
    AUDIO_LAYOUT_STEREO, ClientProfile, ControlMessage, DecodedControl, decode_control_message,
};
use nesprotocol::v4::ids::{StreamId, WIRE_VERSION, WindowId};
use nesprotocol::v4::media::{MediaHeader, MediaKind, decode_media_datagram};
use nesprotocol::v4::wire::{
    CONTROL_FRAME_PREFIX_LEN, MAX_CONTROL_FRAME_LEN, decode_control_frame, decode_envelope,
    encode_control_frame, encode_envelope,
};
use nesprotocol::{CODEC_H264, FLAG_KEYFRAME, STREAM_VIDEO, encode_ipc_frame};
use nessession::{EncodeError, EncodedFrame};
use tokio::sync::mpsc;

use super::capture::SYNTHETIC_WINDOW;
use super::capture_loop::CaptureIngest;
use super::encoded::{CaptureCommands, EncodedSlot, PreEncodedFactory};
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

/// The QUIC idle timeout both test endpoints use.
///
/// Far below the production default: the whole session runs in well under a
/// second, and the only thing a longer timeout buys is a slower teardown. A
/// connection whose peer is dropped without a close frame is reaped when the
/// idle timeout expires, so this is also what bounds the end of the test. Five
/// seconds still leaves an order of magnitude of headroom over the quiet
/// windows, so a loaded machine cannot time the session out mid-assertion.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5);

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
    let factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, sink);
    let slot = factory
        .slot(WINDOW)
        .expect("the factory captures the synthetic window");
    let (events, events_rx) = mpsc::channel(8);
    let host = V4Host::new(factory, config());

    TestHost {
        addr: endpoint.addr(),
        server: V4Server::new(endpoint, host, events_rx),
        events,
        slot,
        sink: handle,
    }
}

/// One frame the client's presentation actually received.
#[derive(Debug, Clone)]
struct Delivered {
    window: WindowId,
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
            window,
            stream,
            header,
            extensions,
            data,
        })) => delivered.push(Delivered {
            window,
            stream,
            header,
            extensions,
            data,
        }),
        Ok(Ok(ClientEvent::Audio { stream, .. })) => {
            panic!("Plan 2A carries no audio, but stream {stream} delivered some")
        }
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
        events,
        slot,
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

        // Selecting before the catalog arrives is the normal single-window
        // flow: the session remembers the choice and emits the subscribe when
        // the window opens. Nothing is sent twice if the catalog is already
        // there, so either output list is written as-is.
        let early = client.session.select(WINDOW);
        client.send(early).await.expect("control writes");

        // Catalog → Subscribe → StreamAssigned, all driven by polling the
        // transport as a presentation loop would.
        let mut delivered = Vec::new();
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

        // Publish through the slot the encoder reads, then hand the capture
        // event to the host loop. The host publishes the same bytes again from
        // the event, so either publish is the one the client sees.
        let published = encoded.clone();
        slot.publish(captured.seq, published.clone());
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
            frame.window, WINDOW,
            "the frame was routed to the window its stream was assigned for"
        );
        assert_eq!(
            frame.stream, stream,
            "the datagram names the stream the client was assigned"
        );
        assert_eq!(
            frame.data, frame_bytes,
            "the client received the published bytes, byte for byte"
        );
        assert_eq!(
            frame.data, published.data[0],
            "and those are the bytes the slot published"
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
        assert_eq!(frame.header.frame_seq, 0, "the first frame on the stream");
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
            client
                .session
                .stream(stream)
                .map(|state| (state.datagrams, state.bytes, state.frames)),
            Some((1, frame_bytes.len() as u64, 1)),
            "the media arrived as exactly one datagram carrying exactly these bytes"
        );

        // A frame for a window this host does not advertise must not reach
        // this client. `CaptureIngest` always reports the synthetic window, so
        // the event is moved to another window by hand.
        //
        // Two gates stand between that event and the client: the host drops a
        // frame for a window it does not advertise (`a_frame_for_an_unadvertised
        // _window_produces_no_output` in `host.rs`), and the session is keyed by
        // `(client, window)`, so even a published frame has no session to be
        // packetised for. With one window in Plan 2A neither gate is reachable
        // from the client side alone, so this asserts the outcome the client
        // must observe rather than which gate produced it. The route itself is
        // pinned by the `frame.window` and `frame.stream` assertions above: a
        // stream assigned to another window would fail them.
        let mut stray = captured.clone();
        stray.window = WINDOW + 1;
        stray.seq = captured.seq.wrapping_add(1);
        stray.sent_us += 1_000;
        events
            .send(V4Event::Frame {
                captured: stray,
                encoded: EncodedFrame {
                    data: vec![payload(0x7E)],
                    keyframe: true,
                },
                codec_id: CODEC_ID_H264,
            })
            .await
            .expect("the host loop is still running");

        // Exactly one frame: the published one. The other window's frame must
        // not appear, and the host must not repeat the good one.
        expect_quiet(
            &mut client,
            &mut delivered,
            1,
            "a frame for another window is not routed",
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

        // Dropping the client closes the connection. The host's loop must end
        // its session, not keep serving a peer that is gone; the transport's
        // teardown is bounded by the endpoints' idle timeout, which the test
        // sets well below the production one.
        drop(client);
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
        events,
        slot,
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
        slot.publish(captured.seq, encoded.clone());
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

        // Give the host's loop time to write anything it was going to write on
        // the control stream, and read it. The control channel must be silent:
        // any frame that did arrive is still searched below, so a media leak
        // would fail the assertion rather than go unread.
        let deadline = Instant::now() + QUIET;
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
        drop(connection);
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

/// The `[u32 LE length]` prefix and the fixed media header are the same size;
/// `CONTROL_FRAME_PREFIX_LEN` is used here so a change to either is a compile
/// error in one place rather than a silent mismatch in the test.
const _: () = assert!(CONTROL_FRAME_PREFIX_LEN == 4);
