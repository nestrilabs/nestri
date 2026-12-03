//! The v4 client transport: one iroh connection carrying the control stream
//! and the media datagrams.
//!
//! Task 5 of Plan 2A. One connection, one bidirectional stream, one ALPN:
//! [`ALPN_V4`]. The client opens the stream and writes its `Hello` on it before
//! anything else, because the host accepts that stream (a bidi stream is
//! invisible to the peer until its first byte). Control frames are the shared
//! `[u32 LE length][envelope]` framing from [`nesprotocol::v4::wire`], never a
//! second spelling of the prefix. Media arrives only as datagrams.
//!
//! The state machine is [`ClientSession`], not this module: `next` feeds it
//! one control envelope or one media datagram and returns the media it produced
//! for the presentation. Any control messages the session produces in response
//! (a `Subscribe` for a window that opened after it was selected) are written
//! back on the same stream before `next` returns. Media bytes never enter a
//! control frame.

use anyhow::Context;
use iroh::Endpoint;
use iroh::endpoint::{Connection, RecvStream, SendStream, presets};
use nesprotocol::v4::control::{ClientProfile, ControlMessage};
use nesprotocol::v4::ids::{StreamId, WindowId};
use nesprotocol::v4::media::MediaHeader;
use nesprotocol::v4::wire::{
    MAX_CONTROL_FRAME_LEN, decode_control_frame, encode_control_frame, encode_envelope,
};
use nesprotocol::v4::{ALPN_V4, WireError};
use tokio::sync::mpsc;

use super::session::{ClientError, ClientInput, ClientOutput, ClientSession};
use crate::ticket::NestriTicket;

/// A client for one v4 session over an iroh connection.
///
/// `session` is public because the presentation owns selection, reports and
/// probes; this type owns only the wire. The endpoint is held because dropping
/// it closes the connection, and the reader task is held so its lifetime is
/// tied to the client rather than to a detached spawn.
pub struct V4Client {
    /// The v4 state machine, exactly as `nesclient::v4` builds it.
    pub session: ClientSession,
    /// The connection the control stream and datagrams travel on.
    connection: Connection,
    /// The write half of the one control stream.
    control_send: SendStream,
    /// Complete control frames, prefix included, read off the stream by the
    /// reader task.
    ///
    /// A raw `read_exact` on the control stream is not cancel-safe: dropping it
    /// halfway through a frame loses the stream's framing for every later
    /// message. The reader task owns the stream, so `next` can race datagrams
    /// against a channel receive without ever cancelling a partial frame read.
    control_rx: mpsc::Receiver<Vec<u8>>,
    /// Kept alive for the connection's lifetime.
    _endpoint: Endpoint,
    /// The control reader. Ends on EOF or a framing refusal.
    _reader: tokio::task::JoinHandle<()>,
}

/// One thing the presentation receives from [`V4Client::next`].
///
/// Only media is delivered here. Control is the transport's own traffic, and a
/// session that has no media to show produces no event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum V4Event {
    /// One video datagram, routed to its window by the session.
    Frame {
        /// The window the stream belongs to.
        window: WindowId,
        /// The stream the datagram named.
        stream: StreamId,
        /// The validated fixed header, `frame_seq` included.
        header: MediaHeader,
        /// The extension area, header `ext_len` bytes.
        extensions: Vec<u8>,
        /// The datagram payload.
        data: Vec<u8>,
    },
    /// One audio datagram. Audio is one mix per session, so it has no window.
    Audio {
        /// The audio stream the datagram named.
        stream: StreamId,
        /// The validated fixed header.
        header: MediaHeader,
        /// The extension area, header `ext_len` bytes.
        extensions: Vec<u8>,
        /// The datagram payload.
        data: Vec<u8>,
    },
    /// The connection ended: control EOF, or the datagram path is gone.
    Closed,
}

impl V4Client {
    /// Connect to a host and send the handshake.
    ///
    /// Binds a client endpoint, connects on [`ALPN_V4`], opens the one
    /// bidirectional control stream, and writes the session's `Hello` on it
    /// before returning. The host gates every subscription on that hello and
    /// accepts the stream only once its first byte arrives, so this ordering is
    /// part of the protocol rather than a convenience.
    pub async fn connect(ticket: &NestriTicket, profile: ClientProfile) -> anyhow::Result<Self> {
        let endpoint = iroh::Endpoint::builder(presets::N0)
            .bind()
            .await
            .context("could not bind the v4 client endpoint")?;
        let connection = endpoint
            .connect(ticket.endpoint_addr.clone(), ALPN_V4)
            .await
            .context("could not connect to the v4 host")?;
        let (mut control_send, control_recv) = connection
            .open_bi()
            .await
            .context("could not open the v4 control stream")?;

        // The handshake is the first frame on the stream: the host accepts the
        // stream only once its first byte arrives, and refuses any subscription
        // that precedes an accepted hello.
        let mut session = ClientSession::new(profile);
        let hello = session.hello();
        debug_assert_eq!(hello.len(), 1, "a new session greets exactly once");
        write_control_outputs(&mut control_send, hello)
            .await
            .context("could not send the v4 hello")?;

        let (frame_tx, control_rx) = mpsc::channel(64);
        let reader = tokio::spawn(read_control_stream(control_recv, frame_tx));

        Ok(Self {
            session,
            connection,
            control_send,
            control_rx,
            _endpoint: endpoint,
            _reader: reader,
        })
    }

    /// Send control messages produced by the session.
    ///
    /// Each output becomes one envelope and one length-prefixed frame. A media
    /// output is refused: media leaves the client through datagrams, never on
    /// the reliable stream.
    pub async fn send(&mut self, outputs: Vec<ClientOutput>) -> anyhow::Result<()> {
        write_control_outputs(&mut self.control_send, outputs).await
    }

    /// Wait for the next thing the presentation should show.
    ///
    /// Reads one control frame or one datagram, whichever arrives first. A
    /// control message is handed to the session and any control it answers with
    /// is written before the wait resumes. A datagram is handed to the session
    /// as [`ClientInput::MediaDatagram`], and only its `Frame`/`Audio` output is
    /// returned. EOF on the control stream is [`V4Event::Closed`].
    pub async fn next(&mut self) -> anyhow::Result<V4Event> {
        let Self {
            session,
            connection,
            control_send,
            control_rx,
            ..
        } = self;
        loop {
            tokio::select! {
                frame = control_rx.recv() => {
                    let Some(frame) = frame else {
                        // The reader ends on EOF or a framing refusal. Either
                        // way no further control can arrive, and a media
                        // session without its control half is stuck rather
                        // than degraded.
                        return Ok(V4Event::Closed);
                    };
                    // One envelope, prefix stripped by the shared decoder: the
                    // session decodes the envelope itself, exactly as the
                    // host's control reader does on its side.
                    let outputs = accept_control_frame(session, &frame)?;
                    // The session answers some catalog events (a selected
                    // window opening) with control of its own. Those bytes have
                    // to reach the host before the next wait, or the window
                    // never gets a stream.
                    write_control_outputs(control_send, outputs).await?;
                }
                datagram = connection.read_datagram() => {
                    let datagram = match datagram {
                        Ok(datagram) => datagram,
                        // A closed connection is the end of the session, not a
                        // transport error: buffered control has already been
                        // drained by the channel before this branch sees the
                        // close, and the reader reports EOF on its own.
                        Err(error) => {
                            tracing::debug!(%error, "v4 datagram read ended");
                            return Ok(V4Event::Closed);
                        }
                    };
                    if let Some(event) = media_event(session, datagram.to_vec())? {
                        return Ok(event);
                    }
                }
            }
        }
    }
}

/// The control message one session output stands for, if it is control at all.
///
/// `Frame` and `Audio` are media already routed to the presentation; they have
/// no control message and must never be written to the reliable stream.
fn control_message(output: &ClientOutput) -> Option<ControlMessage> {
    Some(match output {
        ClientOutput::Hello {
            version,
            features,
            profile,
        } => ControlMessage::Hello {
            version: *version,
            features: *features,
            profile: profile.clone(),
        },
        ClientOutput::Subscribe { window, profile } => ControlMessage::Subscribe {
            window: *window,
            profile: profile.clone(),
        },
        ClientOutput::Unsubscribe { window } => ControlMessage::Unsubscribe { window: *window },
        ClientOutput::BitrateUpdate { window, kbps } => ControlMessage::BitrateUpdate {
            window: *window,
            bitrate_kbps: *kbps,
        },
        ClientOutput::RequestKeyframe { window, stream } => ControlMessage::RequestKeyframe {
            window: *window,
            stream: *stream,
        },
        ClientOutput::Feedback(report) => ControlMessage::ReceiverReport(report.clone()),
        ClientOutput::ClockProbe(probe) => ControlMessage::ClockProbe(*probe),
        ClientOutput::Frame { .. } | ClientOutput::Audio { .. } => return None,
    })
}

/// One control message as a complete stream frame: `[u32 LE len][envelope]`.
///
/// The frame is built by the shared wire functions, so the client cannot drift
/// from the host's prefix: envelope bytes from [`encode_envelope`], framed by
/// [`encode_control_frame`].
fn frame_for(message: &ControlMessage) -> Result<Vec<u8>, WireError> {
    let envelope = message.encode()?;
    let mut envelope_bytes = Vec::new();
    encode_envelope(&mut envelope_bytes, &envelope)?;
    let mut frame = Vec::new();
    encode_control_frame(&mut frame, &envelope_bytes)?;
    Ok(frame)
}

/// Hand one complete control frame to the session.
///
/// The frame carries its own `[u32 LE length]` prefix; [`decode_control_frame`]
/// is what strips it, and [`ClientInput::ControlBytes`] gets the envelope only.
/// One function for the one seam, so a frame can never be handed over with its
/// prefix still on (the session would read it as envelope bytes) or with it
/// already stripped (the decoder would read envelope bytes as a length).
fn accept_control_frame(
    session: &mut ClientSession,
    frame: &[u8],
) -> Result<Vec<ClientOutput>, ClientError> {
    let (envelope, consumed) = decode_control_frame(frame)?;
    debug_assert_eq!(consumed, frame.len(), "a whole frame was handed over");
    session.handle(ClientInput::ControlBytes(envelope.to_vec()))
}

/// Drain every complete control frame from `buffer`, leaving a partial tail.
///
/// A truncated prefix or body is "not here yet", not an error: the next read
/// completes it. Any other refusal (a zero-length frame, one past the ceiling)
/// is a framing loss and is returned.
fn drain_control_frames(buffer: &mut Vec<u8>) -> Result<Vec<Vec<u8>>, WireError> {
    let mut frames = Vec::new();
    loop {
        let consumed = match decode_control_frame(buffer) {
            Ok((_envelope, consumed)) => consumed,
            // More bytes are needed; the bytes already here stay in `buffer`.
            Err(
                WireError::TruncatedControlFramePrefix { .. }
                | WireError::TruncatedControlFrame { .. },
            ) => break,
            Err(error) => return Err(error),
        };
        // The whole frame, prefix included: `next` reads it with the same
        // `decode_control_frame` the host uses, so the two sides cannot
        // disagree about where a frame starts.
        frames.push(buffer[..consumed].to_vec());
        buffer.drain(..consumed);
    }
    Ok(frames)
}

/// Hand one media datagram to the session and return its media event.
///
/// The datagram travels as [`ClientInput::MediaDatagram`], so the session does
/// the reassembly routing, the FEC-extension consistency check and the
/// per-stream counters. Only `Frame`/`Audio` can come back from a datagram.
fn media_event(
    session: &mut ClientSession,
    datagram: Vec<u8>,
) -> Result<Option<V4Event>, ClientError> {
    let outputs = session.handle(ClientInput::MediaDatagram(datagram))?;
    Ok(outputs.into_iter().find_map(event_from))
}

/// The presentation event for one session output, if it is media.
fn event_from(output: ClientOutput) -> Option<V4Event> {
    match output {
        ClientOutput::Frame {
            window,
            stream,
            header,
            extensions,
            data,
        } => Some(V4Event::Frame {
            window,
            stream,
            header,
            extensions,
            data,
        }),
        ClientOutput::Audio {
            stream,
            header,
            extensions,
            data,
        } => Some(V4Event::Audio {
            stream,
            header,
            extensions,
            data,
        }),
        _ => None,
    }
}

/// Read control frames off the stream into `frames` until EOF or a refusal.
///
/// The buffer is the whole point: a read may stop anywhere inside a frame, and
/// the frame's prefix is only trusted once its four bytes are all here. A frame
/// is sent whole, prefix included, so `next` never has to deal with a partial
/// one.
async fn read_control_stream(mut recv: RecvStream, frames: mpsc::Sender<Vec<u8>>) {
    let mut buffer = Vec::new();
    loop {
        let chunk = match recv.read_chunk(MAX_CONTROL_FRAME_LEN).await {
            Ok(Some(chunk)) => chunk,
            // EOF: the host finished its side of the control stream.
            Ok(None) => return,
            Err(error) => {
                tracing::debug!(%error, "v4 control stream read ended");
                return;
            }
        };
        buffer.extend_from_slice(&chunk);

        let drained = match drain_control_frames(&mut buffer) {
            Ok(drained) => drained,
            Err(error) => {
                // A zero-length or oversized frame corrupts the stream's
                // boundaries: the next prefix would be read at the wrong byte,
                // so the session cannot continue on this stream.
                tracing::warn!(%error, "v4 control framing lost; ending the session");
                return;
            }
        };
        for frame in drained {
            if frames.send(frame).await.is_err() {
                return;
            }
        }
    }
}

/// Write every control output as one frame.
async fn write_control_outputs(
    send: &mut SendStream,
    outputs: Vec<ClientOutput>,
) -> anyhow::Result<()> {
    for output in outputs {
        let message = control_message(&output).ok_or_else(|| {
            anyhow::anyhow!("a media output belongs on a datagram, not the control stream")
        })?;
        let frame = frame_for(&message)?;
        send.write_all(&frame)
            .await
            .context("the v4 control stream write failed")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::clock::ClockProbe;
    use nesprotocol::v4::control::{
        AUDIO_LAYOUT_STEREO, CaptureSources, DecodedControl, WindowInfo, WindowRole,
        decode_control_message,
    };
    use nesprotocol::v4::fec::{FEC_SCHEME_RS, FecParams};
    use nesprotocol::v4::ids::WIRE_VERSION;
    use nesprotocol::v4::media::{
        FLAG_EXTENSION_PRESENT, FLAG_KEYFRAME, MEDIA_VERSION, MediaKind, StreamDescriptor,
        VideoStreamDescriptor, encode_media_header,
    };
    use nesprotocol::v4::report::{PathKind, ReceiverReport, StreamSample};
    use nesprotocol::v4::wire::{CONTROL_FRAME_PREFIX_LEN, decode_envelope, put_tlv};

    fn profile() -> ClientProfile {
        ClientProfile {
            codec_id: 7,
            bit_depth: 10,
            chroma: 1,
            width: 1920,
            height: 1080,
            fps: 60,
            initial_bitrate_kbps: 20_000,
            audio_layouts: AUDIO_LAYOUT_STEREO,
        }
    }

    fn window(id: WindowId) -> WindowInfo {
        WindowInfo {
            id,
            title: format!("window {id}"),
            app_id: None,
            role: WindowRole::Regular,
            width: 1920,
            height: 1080,
            focused: true,
            fullscreen: false,
            primary: false,
            sources: CaptureSources::LAYER,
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
                data_packets: 1,
                repair_packets: 0,
                group: 0,
            },
        })
    }

    fn report() -> ReceiverReport {
        ReceiverReport {
            sample_seq: 42,
            samples: vec![StreamSample {
                stream_id: 9,
                frames: 3,
                bytes: 900,
                lost_packets: 0,
                repaired_packets: 0,
                queue_delay_us: 1_200,
                rtt_us: 8_000,
                path: PathKind::Direct,
                decode_fps: 60,
            }],
        }
    }

    fn probe() -> ClockProbe {
        ClockProbe {
            nonce: 77,
            client_send_us: 1_000,
            host_recv_us: 2_000,
            host_send_us: 3_000,
            client_recv_us: 4_000,
        }
    }

    fn frame_output() -> ClientOutput {
        ClientOutput::Frame {
            window: 7,
            stream: 9,
            header: MediaHeader {
                version: MEDIA_VERSION,
                kind: MediaKind::Video,
                flags: FLAG_KEYFRAME,
                reserved: 0,
                stream_id: 9,
                frame_seq: 1,
                packet_index: 0,
                packet_count: 1,
                sent_us: 0,
                ext_len: 0,
            },
            extensions: Vec::new(),
            data: b"pixels".to_vec(),
        }
    }

    fn audio_output() -> ClientOutput {
        ClientOutput::Audio {
            stream: 11,
            header: MediaHeader {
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
            },
            extensions: Vec::new(),
            data: b"opus".to_vec(),
        }
    }

    /// Feed one host control message to a session exactly as `next` does:
    /// a complete envelope, prefix stripped.
    fn feed(session: &mut ClientSession, message: ControlMessage) -> Vec<ClientOutput> {
        let envelope = message.encode().expect("message encodes");
        let mut bytes = Vec::new();
        encode_envelope(&mut bytes, &envelope).expect("envelope encodes");
        session
            .handle(ClientInput::ControlBytes(bytes))
            .expect("a known control message is accepted")
    }

    /// Feed one host control message and insist it is metadata only.
    fn feed_meta(session: &mut ClientSession, message: ControlMessage) {
        assert!(
            feed(session, message).is_empty(),
            "metadata control emits no output"
        );
    }

    #[test]
    fn client_outputs_map_to_control_messages() {
        let hello = ClientOutput::Hello {
            version: WIRE_VERSION,
            features: 0,
            profile: profile(),
        };
        let subscribe = ClientOutput::Subscribe {
            window: 7,
            profile: profile(),
        };
        let unsubscribe = ClientOutput::Unsubscribe { window: 7 };
        let bitrate = ClientOutput::BitrateUpdate {
            window: 7,
            kbps: 8_000,
        };
        let keyframe = ClientOutput::RequestKeyframe {
            window: 7,
            stream: 9,
        };
        let feedback = ClientOutput::Feedback(report());
        let clock = ClientOutput::ClockProbe(probe());

        let cases: Vec<(ClientOutput, ControlMessage)> = vec![
            (
                hello,
                ControlMessage::Hello {
                    version: WIRE_VERSION,
                    features: 0,
                    profile: profile(),
                },
            ),
            (
                subscribe,
                ControlMessage::Subscribe {
                    window: 7,
                    profile: profile(),
                },
            ),
            (unsubscribe, ControlMessage::Unsubscribe { window: 7 }),
            (
                bitrate,
                ControlMessage::BitrateUpdate {
                    window: 7,
                    bitrate_kbps: 8_000,
                },
            ),
            (
                keyframe,
                ControlMessage::RequestKeyframe {
                    window: 7,
                    stream: 9,
                },
            ),
            (feedback, ControlMessage::ReceiverReport(report())),
            (clock, ControlMessage::ClockProbe(probe())),
        ];

        for (output, expected) in cases {
            let message = control_message(&output)
                .unwrap_or_else(|| panic!("{output:?} is control and must map"));
            assert_eq!(message, expected, "the mapping keeps every field");

            let frame = frame_for(&message).expect("the message frames");
            assert!(
                frame.len() > CONTROL_FRAME_PREFIX_LEN,
                "one frame holds the prefix and an envelope"
            );
            let declared = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
            assert_eq!(
                declared,
                frame.len() - CONTROL_FRAME_PREFIX_LEN,
                "the prefix is the envelope length, never the body's"
            );
            assert_eq!(
                u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]),
                u32::try_from(frame.len() - CONTROL_FRAME_PREFIX_LEN).expect("fits u32"),
                "little-endian u32"
            );

            let (envelope_bytes, consumed) =
                decode_control_frame(&frame).expect("the shared framing reads it back");
            assert_eq!(consumed, frame.len(), "one frame, wholly consumed");
            let envelope = decode_envelope(envelope_bytes).expect("a well-formed envelope");
            match decode_control_message(&envelope).expect("a known message") {
                DecodedControl::Message(got) => assert_eq!(got, expected),
                other => panic!("expected a message, got {other:?}"),
            }
        }

        // Media already routed to the presentation has no control message.
        assert!(
            control_message(&frame_output()).is_none(),
            "video media is not control"
        );
        assert!(
            control_message(&audio_output()).is_none(),
            "audio media is not control"
        );
    }

    #[test]
    fn a_two_message_control_buffer_is_drained_with_prefix_decode() {
        let first = ControlMessage::WindowOpened(window(7));
        let second = ControlMessage::StreamAssigned {
            window: 7,
            stream: 9,
            descriptor: video_descriptor(7, 9),
        };
        let first_frame = frame_for(&first).expect("first frames");
        let first_len = first_frame.len();
        let second_frame = frame_for(&second).expect("second frames");

        let mut buffer = first_frame;
        buffer.extend_from_slice(&second_frame);

        let frames = drain_control_frames(&mut buffer).expect("two complete frames");
        assert!(buffer.is_empty(), "both frames are consumed");
        assert_eq!(frames.len(), 2, "one frame per message");
        assert_eq!(
            frames[0].len(),
            first_len,
            "a drained frame keeps its prefix, so the reader can decode it again"
        );

        let decoded: Vec<ControlMessage> = frames
            .iter()
            .map(|frame| {
                let (envelope_bytes, consumed) =
                    decode_control_frame(frame).expect("the frame's own prefix frames it");
                assert_eq!(consumed, frame.len(), "the whole frame");
                let envelope = decode_envelope(envelope_bytes).expect("a whole envelope");
                match decode_control_message(&envelope).expect("a known message") {
                    DecodedControl::Message(message) => message,
                    other => panic!("expected a message, got {other:?}"),
                }
            })
            .collect();
        assert_eq!(decoded, vec![first, second]);

        // A frame that has only partly arrived is left for the next read, not
        // consumed as a short frame and not lost.
        buffer.extend_from_slice(&second_frame[..6]);
        let none = drain_control_frames(&mut buffer).expect("a partial frame is not an error");
        assert!(none.is_empty());
        assert_eq!(buffer.len(), 6, "the partial frame stays in the buffer");

        // A prefix that names a frame past the ceiling is a framing loss, not a
        // frame that will eventually arrive.
        let mut hostile = Vec::new();
        hostile.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(drain_control_frames(&mut hostile).is_err());
    }

    /// The seam between the stream reader and the session. A frame carries its
    /// prefix; the session must receive the envelope only. Getting this wrong
    /// in either direction turns the first four envelope bytes into a length.
    #[test]
    fn a_control_frame_is_decoded_with_its_prefix_and_handed_to_the_session() {
        let frame = frame_for(&ControlMessage::WindowOpened(window(7))).expect("one frame");

        let mut unselected = ClientSession::new(profile());
        assert!(
            accept_control_frame(&mut unselected, &frame)
                .expect("a whole frame is accepted")
                .is_empty(),
            "catalog metadata alone emits no control"
        );
        assert!(unselected.catalog().contains(7), "the session saw the open");

        let mut selected = ClientSession::new(profile());
        assert!(
            selected.select(7).is_empty(),
            "the window is not open yet, so selection emits nothing"
        );
        assert_eq!(
            accept_control_frame(&mut selected, &frame).expect("a whole frame is accepted"),
            vec![ClientOutput::Subscribe {
                window: 7,
                profile: profile(),
            }],
            "the open completes the selection and returns the subscribe to write"
        );

        // The prefix-stripped bytes are not a frame: the first four envelope
        // bytes would be read as an absurd length.
        assert!(
            accept_control_frame(&mut unselected, &frame[CONTROL_FRAME_PREFIX_LEN..]).is_err(),
            "an envelope without its prefix is not a frame"
        );
    }

    #[test]
    fn a_media_datagram_is_handed_to_the_session_with_header_and_extensions() {
        let mut session = ClientSession::new(profile());
        feed_meta(&mut session, ControlMessage::WindowOpened(window(7)));
        let subscribed = session.select(7);
        assert_eq!(subscribed.len(), 1, "the selected window subscribes once");
        feed_meta(
            &mut session,
            ControlMessage::StreamAssigned {
                window: 7,
                stream: 9,
                descriptor: video_descriptor(7, 9),
            },
        );

        // A per-frame extension the session must carry through untouched. A
        // tag outside the FEC block, so this test is about transport instead of
        // group arithmetic.
        let mut extensions = Vec::new();
        put_tlv(&mut extensions, 0x8100, b"capture-ts");
        let header = MediaHeader {
            version: MEDIA_VERSION,
            kind: MediaKind::Video,
            flags: FLAG_KEYFRAME,
            reserved: 0,
            stream_id: 9,
            frame_seq: 42,
            packet_index: 0,
            packet_count: 1,
            sent_us: 1_700_000_000,
            ext_len: extensions.len() as u16,
        };
        let mut datagram = Vec::new();
        encode_media_header(&mut datagram, &header);
        datagram.extend_from_slice(&extensions);
        datagram.extend_from_slice(b"encoded frame bytes");

        let event = media_event(&mut session, datagram)
            .expect("a well-formed datagram never ends the session")
            .expect("an assigned video stream produces a frame");
        match event {
            V4Event::Frame {
                window,
                stream,
                header: got_header,
                extensions: got_extensions,
                data,
            } => {
                assert_eq!(window, 7, "the session routes by the header's stream");
                assert_eq!(stream, 9);
                // The encoder derives the extension-presence flag from
                // `ext_len`; every other byte is the caller's.
                let expected = MediaHeader {
                    flags: header.flags | FLAG_EXTENSION_PRESENT,
                    ..header
                };
                assert_eq!(got_header, expected, "the whole fixed header survives");
                assert_eq!(got_header.frame_seq, 42);
                assert_eq!(got_extensions, extensions, "the extension area survives");
                assert_eq!(data, b"encoded frame bytes");
            }
            other => panic!("expected a frame, got {other:?}"),
        }
        assert_eq!(
            session.stream(9).map(|state| state.datagrams),
            Some(1),
            "the session, not the transport, counted the datagram"
        );

        // A datagram for a stream nobody assigned is the session's to ignore.
        let mut stray = Vec::new();
        encode_media_header(
            &mut stray,
            &MediaHeader {
                stream_id: 12,
                ..header
            },
        );
        assert_eq!(
            media_event(&mut session, stray).expect("a stray datagram is not an error"),
            None
        );
        assert_eq!(session.ignored_media_datagrams(), 1);
    }
}
