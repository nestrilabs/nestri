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

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::Context;
use iroh::Endpoint;
use iroh::endpoint::{Connection, ConnectionError, ReadError, RecvStream, SendStream, presets};
use nesprotocol::v4::control::{ClientProfile, ControlMessage};
use nesprotocol::v4::ids::{StreamId, WindowId};
use nesprotocol::v4::media::MediaHeader;
use nesprotocol::v4::wire::{
    MAX_CONTROL_FRAME_LEN, decode_control_frame, encode_control_frame, encode_envelope,
};
use nesprotocol::v4::{ALPN_V4, WireError};
use tokio::sync::mpsc;

use super::session::{
    ClientError, ClientInput, ClientOutput, ClientSession, HostRefusal, SessionOutcome,
};
use crate::ticket::NestriTicket;

/// How many whole control frames may wait for the writer before a caller's
/// `send`/`next` waits for room.
const CONTROL_QUEUE: usize = 64;

/// A client for one v4 session over an iroh connection.
///
/// `session` is public because the presentation owns selection, reports and
/// probes; this type owns only the wire. The endpoint is held because dropping
/// it closes the connection, and the reader and writer tasks are held so their
/// lifetimes are tied to the client rather than to detached spawns.
pub struct V4Client {
    /// The v4 state machine, exactly as `nesclient::v4` builds it.
    pub session: ClientSession,
    /// The connection the control stream and datagrams travel on.
    connection: Connection,
    /// Whole encoded control frames waiting for the writer task.
    ///
    /// `mpsc::Sender::send` is cancel-safe: a cancelled enqueue either delivers
    /// this whole frame or nothing at all, never a prefix. No caller ever awaits
    /// `SendStream::write_all` (which is *not* cancel-safe), so a timeout in a
    /// presentation loop cannot tear a frame and desynchronise the host's
    /// `[u32 LE length]` reader.
    control_tx: mpsc::Sender<Vec<u8>>,
    /// A write failure reported by the writer task, so `next` can return it
    /// instead of waiting forever on a stream that is no longer being written.
    writer_failed: mpsc::Receiver<anyhow::Error>,
    /// What the control reader saw: a whole frame, EOF, or a failure.
    ///
    /// A raw `read_exact`/`read_chunk` on the control stream is driven only by
    /// the reader task; cancelling `next` cancels a channel receive, never a
    /// partial frame read.
    control_rx: mpsc::Receiver<ControlItem>,
    /// Media already produced but not yet returned, in production order.
    ///
    /// More than one output can come out of one input (and `send` can be given
    /// media by mistake); queueing keeps the order instead of dropping the
    /// extras. `next` returns these before waiting for new wire traffic.
    pending: VecDeque<V4Event>,
    /// Whether a clean close was already observed. Further `next` calls drain
    /// `pending` and then report `Closed`; they do not turn the finished
    /// session into a reader-failure error.
    closed: bool,
    /// Kept alive for the connection's lifetime.
    _endpoint: Endpoint,
    /// Writes whole frames to the control stream. Ends when the queue closes or
    /// a write fails.
    _writer: tokio::task::JoinHandle<()>,
    /// Reads control frames. Ends with [`ControlItem::Eof`] or
    /// [`ControlItem::Failed`], never silently.
    _reader: tokio::task::JoinHandle<()>,
}

/// One item from the control reader.
///
/// The terminal items are distinct on purpose: a clean EOF is a session that
/// ended, a failure is a session that broke, and [`V4Client::next`] must not
/// report the second as the first.
#[derive(Debug)]
enum ControlItem {
    /// One complete control frame, `[u32 LE length]` prefix included.
    Frame(Vec<u8>),
    /// The host finished its side of the control stream (or closed the
    /// connection cleanly).
    Eof,
    /// The stream was reset, the framing was lost, or the read failed.
    Failed(anyhow::Error),
}

/// One thing the presentation receives from [`V4Client::next`].
///
/// Media and catalog changes are delivered here. Control the transport itself
/// answers (the subscribe a selection produces) is not an event; a catalog
/// message is, because the presentation owns which window it is showing and a
/// close or a resize changes what it should do.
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
    /// A catalog change the presentation must see.
    ///
    /// Exactly the four host-originated catalog messages: `WindowOpened`,
    /// `WindowChanged`, `WindowClosed` and `PrimaryChanged`. The session has
    /// already applied it when this is returned; the event is the notification,
    /// not a request to re-decode it. Delivering it here is what lets a caller
    /// follow the window it selected instead of the transport swallowing the
    /// close or resize it needed to act on.
    Catalog(ControlMessage),
    /// A host control message the caller must act on.
    ///
    /// Exactly the five lease and input messages: `ControlRequested`,
    /// `ControlGranted`, `ControlReleased`, `ControlRejected` and
    /// `InputRejected`. The session has
    /// not auto-applied a grant: only the caller knows whether the grant answers
    /// its own request, so it calls
    /// [`ClientSession::apply_input_grant`](super::session::ClientSession::apply_input_grant)
    /// when it does. `ControlRequested` carries the host-assigned `request_id`
    /// for `decide_control`, `InputRejected` carries the refusal reason, and a
    /// `ControlReleased` has already cleared the session's local lease.
    Control(ControlMessage),
    /// A typed host refusal.
    ///
    /// The host's `Error` control frame carries no catalog message: the session
    /// records it as a status. The transport takes that status once, right
    /// after applying the frame, and delivers it here so a caller sees the
    /// refusal instead of waiting for a catalog event that will never come.
    /// This is an internal client event, not a wire message; it is delivered
    /// exactly once per refused frame.
    Refused(HostRefusal),
    /// The connection ended: control EOF, or the datagram path is gone.
    Closed,
}

impl V4Client {
    /// Connect to a host and send the handshake.
    ///
    /// Binds a client endpoint with the production [`presets::N0`] stack,
    /// connects on [`ALPN_V4`], opens the one bidirectional control stream, and
    /// writes the session's `Hello` on it before returning. The host gates
    /// every subscription on that hello and accepts the stream only once its
    /// first byte arrives, so this ordering is part of the protocol rather than
    /// a convenience.
    pub async fn connect(ticket: &NestriTicket, profile: ClientProfile) -> anyhow::Result<Self> {
        let endpoint = iroh::Endpoint::builder(presets::N0)
            .bind()
            .await
            .context("could not bind the v4 client endpoint")?;
        Self::connect_with(endpoint, ticket, profile).await
    }

    /// [`V4Client::connect`] over an endpoint the caller configured.
    ///
    /// `connect` is the default: production binds [`presets::N0`], which homes
    /// on a relay and runs discovery, and is what a client outside its own LAN
    /// needs. A caller that does not want either — a LAN-only deployment that
    /// hands out direct endpoints, or a test with both ends in one process —
    /// supplies its own endpoint here: transport limits, relay mode and
    /// discovery policy are the caller's, while the connection, ALPN, control
    /// stream and handshake stay this type's.
    ///
    /// The endpoint is consumed and kept alive for the session; dropping it
    /// closes the connection, [`V4Client::close`] is the orderly way out.
    pub async fn connect_with(
        endpoint: Endpoint,
        ticket: &NestriTicket,
        profile: ClientProfile,
    ) -> anyhow::Result<Self> {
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
        // that precedes an accepted hello. It is written here, before the
        // writer task exists, so `connect` returning is proof the host can see
        // the stream. If `connect` is cancelled during this one write the
        // client is never constructed and the stream is discarded with it.
        let mut session = ClientSession::new(profile);
        let hello = session
            .hello()
            .into_iter()
            .next()
            .context("a new session must greet the host")?;
        let hello = control_message(&hello).context("the hello is a control message")?;
        let hello = frame_for(&hello)?;
        control_send
            .write_all(&hello)
            .await
            .context("could not send the v4 hello")?;

        let (frame_tx, frame_rx) = mpsc::channel(CONTROL_QUEUE);
        let (writer_failed_tx, writer_failed) = mpsc::channel(1);
        let writer = tokio::spawn(write_control_stream(
            control_send,
            frame_rx,
            writer_failed_tx,
        ));
        let (item_tx, control_rx) = mpsc::channel(CONTROL_QUEUE);
        let reader = tokio::spawn(read_control_stream(control_recv, item_tx));

        Ok(Self {
            session,
            connection,
            control_tx: frame_tx,
            writer_failed,
            control_rx,
            pending: VecDeque::new(),
            closed: false,
            _endpoint: endpoint,
            _writer: writer,
            _reader: reader,
        })
    }

    /// End the session on purpose.
    ///
    /// Drops the control sender so the writer task drains every queued frame,
    /// then waits (bounded) for it to finish the stream, and only then closes
    /// the connection. The endpoint close is a drain, not a teardown, so the
    /// frames already queued — a final key-up or `ControlReleased` — are the
    /// ones the host sees before the connection goes.
    pub async fn close(self) {
        let Self {
            connection,
            control_tx,
            _writer,
            _endpoint,
            ..
        } = self;
        drop(control_tx);
        let _ = tokio::time::timeout(Duration::from_secs(2), _writer).await;
        connection.close(0u32.into(), b"v4 client closed");
        _endpoint.close().await;
    }

    /// Send control messages produced by the session.
    ///
    /// Each control output becomes one envelope and one length-prefixed frame,
    /// which is enqueued whole for the writer task. This never awaits a socket
    /// write, so cancelling it cannot tear a frame; it either enqueues a whole
    /// frame or none. A media output is kept, in order, for [`Self::next`] to
    /// return rather than being written to the control stream or dropped.
    pub async fn send(&mut self, outputs: Vec<ClientOutput>) -> anyhow::Result<()> {
        let (control, media) = partition_outputs(outputs);
        self.pending.extend(media);
        enqueue_control(&self.control_tx, control).await
    }

    /// Wait for the next thing the presentation should show.
    ///
    /// Reads one control item or one datagram, whichever arrives first. A
    /// control frame is handed to the session; any control it answers with is
    /// enqueued for the writer and any media it produces is queued. A datagram
    /// is handed over as [`ClientInput::MediaDatagram`] and its media queued.
    /// Queued media is returned in order, one event per call.
    ///
    /// Cancelling `next` is safe: it cancels a channel receive or a datagram
    /// read, never a socket write or a partial frame read. The only bytes that
    /// cross into the stream are whole frames already owned by the writer task.
    ///
    /// # Errors
    ///
    /// A reset connection, a lost control framing, a control read failure, or a
    /// stopped control writer. A clean EOF or application close is
    /// [`V4Event::Closed`], never an error.
    pub async fn next(&mut self) -> anyhow::Result<V4Event> {
        let Self {
            session,
            connection,
            control_tx,
            writer_failed,
            control_rx,
            pending,
            closed,
            ..
        } = self;
        loop {
            if let Some(event) = ready_event(pending, *closed) {
                return Ok(event);
            }
            tokio::select! {
                failure = writer_failed.recv() => {
                    return Err(failure.unwrap_or_else(|| {
                        anyhow::anyhow!("the v4 control writer stopped")
                    }));
                }
                item = control_rx.recv() => {
                    let Some(item) = item else {
                        return Err(anyhow::anyhow!(
                            "the v4 control reader stopped without reporting EOF or a failure"
                        ));
                    };
                    if let Some(event) =
                        step_control(session, control_tx, pending, item).await?
                    {
                        if event == V4Event::Closed {
                            *closed = true;
                        }
                        return Ok(event);
                    }
                }
                datagram = connection.read_datagram() => {
                    match datagram {
                        Ok(datagram) => {
                            let outcome =
                                session.handle(ClientInput::MediaDatagram(datagram.to_vec()))?;
                            let (_, media) = partition_outputs(outcome.outputs);
                            debug_assert!(
                                media.len() <= 1,
                                "one datagram carries at most one media output"
                            );
                            pending.extend(media);
                        }
                        Err(error) if is_clean_close(&error) => {
                            // Drain frames the reader already had, so a frame
                            // that beat the close is not lost to the race, and
                            // queue any media they produce before Closed.
                            let event = finish_clean_close(session, control_rx, pending).await?;
                            *closed = true;
                            return Ok(event);
                        }
                        Err(error) => return Err(anyhow::Error::new(error)),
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
        ClientOutput::Control(message) => message.clone(),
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
///
/// The session returns the catalog message it actually applied, so the event
/// `next` hands back is exactly the state change that happened: there is no
/// second decode that could disagree with it.
fn accept_control_frame(
    session: &mut ClientSession,
    frame: &[u8],
) -> Result<SessionOutcome, ClientError> {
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

/// The next already-known event: queued media first, then `Closed` once a
/// clean close was observed. `None` means the caller must wait for the wire.
///
/// Sticky on purpose: once `closed` is set, every later call keeps reporting
/// `Closed` after draining `pending`. Without it, a close that returned one
/// queued event would make the next call see a closed reader channel and turn a
/// finished session into a spurious error.
fn ready_event(pending: &mut VecDeque<V4Event>, closed: bool) -> Option<V4Event> {
    if let Some(event) = pending.pop_front() {
        return Some(event);
    }
    closed.then_some(V4Event::Closed)
}

/// Split session outputs into the control to write and the media to show,
/// preserving order within each kind.
///
/// Nothing is dropped: a second media output stays in the list, and a media
/// output never becomes a control message. The two paths are disjoint by
/// construction.
fn partition_outputs(outputs: Vec<ClientOutput>) -> (Vec<ControlMessage>, Vec<V4Event>) {
    let mut control = Vec::new();
    let mut media = Vec::new();
    for output in outputs {
        match output {
            ClientOutput::Frame {
                window,
                stream,
                header,
                extensions,
                data,
            } => media.push(V4Event::Frame {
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
            } => media.push(V4Event::Audio {
                stream,
                header,
                extensions,
                data,
            }),
            other => control.push(
                control_message(&other).expect("every non-media output maps to a control message"),
            ),
        }
    }
    (control, media)
}

/// Encode and enqueue whole control frames for the writer task.
///
/// The queue carries complete `[u32 LE length][envelope]` frames only. An
/// `mpsc::Sender::send` that is cancelled delivers no frame at all, so a caller
/// timeout can lose a message but can never leave half a frame on the stream.
async fn enqueue_control(
    control_tx: &mpsc::Sender<Vec<u8>>,
    messages: Vec<ControlMessage>,
) -> anyhow::Result<()> {
    for message in messages {
        let frame = frame_for(&message)?;
        control_tx
            .send(frame)
            .await
            .map_err(|_| anyhow::anyhow!("the v4 control writer has stopped"))?;
    }
    Ok(())
}

/// Take a refusal the session recorded while applying one control frame.
///
/// A host `Error` is a status, not one of the four catalog messages, so
/// `SessionOutcome::catalog` is `None` for it. Taking the status here turns it
/// into a one-shot [`V4Event::Refused`]: no later poll can see the same
/// refusal and apply it twice, and a caller waiting for an event is not left
/// blocked on a message the session already consumed.
fn queue_refusal(session: &mut ClientSession, pending: &mut VecDeque<V4Event>) {
    if let Some(status) = session.take_status() {
        pending.push_back(V4Event::Refused(status));
    }
}

/// Apply one control item. `Some(event)` ends the wait, `None` means keep
/// waiting; a failure is an error, and EOF is `Closed` (never an error).
async fn step_control(
    session: &mut ClientSession,
    control_tx: &mpsc::Sender<Vec<u8>>,
    pending: &mut VecDeque<V4Event>,
    item: ControlItem,
) -> anyhow::Result<Option<V4Event>> {
    match item {
        ControlItem::Frame(frame) => {
            let outcome = accept_control_frame(session, &frame)?;
            let (control, media) = partition_outputs(outcome.outputs);
            // A refusal is delivered before any media or catalog event from
            // the same frame: it is the frame's outcome, not an increment.
            queue_refusal(session, pending);
            pending.extend(media);
            if let Some(message) = outcome.catalog {
                pending.push_back(V4Event::Catalog(message));
            }
            if let Some(message) = outcome.control {
                pending.push_back(V4Event::Control(message));
            }
            enqueue_control(control_tx, control).await?;
            Ok(None)
        }
        ControlItem::Eof => Ok(Some(V4Event::Closed)),
        ControlItem::Failed(error) => Err(error),
    }
}

/// Whether a datagram-read failure is a clean end of the connection.
///
/// The host closing the connection on purpose (`ApplicationClosed`) or this
/// side having closed it (`LocallyClosed`) is the session ending. A reset, a
/// timeout, a transport/protocol error or an automatic connection close is not:
/// those are reported as errors instead of being disguised as a clean close.
fn is_clean_close(error: &ConnectionError) -> bool {
    matches!(
        error,
        ConnectionError::ApplicationClosed(_) | ConnectionError::LocallyClosed
    )
}

/// Classify a control-stream read failure into the reader's terminal item.
///
/// EOF travels as [`ControlItem::Eof`]. A connection lost to a clean
/// application close is EOF too. A stream reset, a closed stream, a timeout, a
/// transport error or a rejected 0-RTT stream is [`ControlItem::Failed`].
fn control_stream_end(error: ReadError) -> ControlItem {
    match error {
        ReadError::ConnectionLost(ConnectionError::ApplicationClosed(_))
        | ReadError::ConnectionLost(ConnectionError::LocallyClosed) => ControlItem::Eof,
        other => ControlItem::Failed(anyhow::Error::new(other)),
    }
}

/// Drain the control items already queued when the datagram path closed
/// cleanly, then end.
///
/// The close and the control frames that preceded it race, so returning
/// `Closed` without looking would drop a frame nondeterministically depending
/// on which future `select!` polled first. Here every frame the reader already
/// handed over is applied, its media queued, and only then `Closed` is
/// returned. Control those frames ask for is not enqueued: the host has closed
/// the connection and cannot act on it.
async fn finish_clean_close(
    session: &mut ClientSession,
    control_rx: &mut mpsc::Receiver<ControlItem>,
    pending: &mut VecDeque<V4Event>,
) -> anyhow::Result<V4Event> {
    loop {
        match control_rx.recv().await {
            Some(ControlItem::Frame(frame)) => {
                let outcome = accept_control_frame(session, &frame)?;
                let (control, media) = partition_outputs(outcome.outputs);
                if !control.is_empty() {
                    tracing::debug!(
                        messages = control.len(),
                        "dropping control produced after the host closed the connection"
                    );
                }
                // The close can race the frame that carried a refusal; take it
                // before any catalog or media from the same frame so the
                // caller sees the refusal rather than a silent end.
                queue_refusal(session, pending);
                pending.extend(media);
                if let Some(message) = outcome.catalog {
                    pending.push_back(V4Event::Catalog(message));
                }
                if let Some(message) = outcome.control {
                    pending.push_back(V4Event::Control(message));
                }
            }
            Some(ControlItem::Eof) => {
                return Ok(pending.pop_front().unwrap_or(V4Event::Closed));
            }
            Some(ControlItem::Failed(error)) => return Err(error),
            None => {
                return Err(anyhow::anyhow!(
                    "the v4 control reader stopped without reporting EOF or a failure"
                ));
            }
        }
    }
}

/// Read control frames off the stream into `items` until EOF or a failure.
///
/// The buffer is the whole point: a read may stop anywhere inside a frame, and
/// the frame's prefix is only trusted once its four bytes are all here. A frame
/// is sent whole, prefix included, so `next` never has to deal with a partial
/// one. Every exit sends exactly one terminal item: [`ControlItem::Eof`] for a
/// clean end, [`ControlItem::Failed`] for a reset, a closed stream, a read
/// error or a lost framing.
async fn read_control_stream(mut recv: RecvStream, items: mpsc::Sender<ControlItem>) {
    let mut buffer = Vec::new();
    let end = loop {
        let chunk = match recv.read_chunk(MAX_CONTROL_FRAME_LEN).await {
            Ok(Some(chunk)) => chunk,
            // EOF: the host finished its side of the control stream.
            Ok(None) => break ControlItem::Eof,
            Err(error) => break control_stream_end(error),
        };
        buffer.extend_from_slice(&chunk);

        let drained = match drain_control_frames(&mut buffer) {
            Ok(drained) => drained,
            Err(error) => {
                // A zero-length or oversized frame corrupts the stream's
                // boundaries: the next prefix would be read at the wrong byte,
                // so the session cannot continue on this stream.
                tracing::warn!(%error, "v4 control framing lost; ending the session");
                break ControlItem::Failed(anyhow::Error::new(error));
            }
        };
        for frame in drained {
            if items.send(ControlItem::Frame(frame)).await.is_err() {
                return;
            }
        }
    };
    // The receiver is gone only if the client was dropped; sending the terminal
    // item then fails, which is fine.
    let _ = items.send(end).await;
}

/// Write whole frames to the control stream until the queue closes.
///
/// This is the only code that touches `SendStream::write_all`. A caller's
/// cancelled `send`/`next` never reaches it, so a frame is written from its
/// first prefix byte to its last envelope byte with no cancellation point in
/// between. A write failure is reported once, then the task ends so senders
/// fail instead of queueing into a dead stream.
async fn write_control_stream(
    mut send: SendStream,
    mut frames: mpsc::Receiver<Vec<u8>>,
    failed: mpsc::Sender<anyhow::Error>,
) {
    while let Some(frame) = frames.recv().await {
        if let Err(error) = send.write_all(&frame).await {
            tracing::warn!(%error, "v4 control stream write failed");
            let _ = failed
                .send(anyhow::Error::new(error).context("the v4 control stream write failed"))
                .await;
            return;
        }
    }
    let _ = send.finish();
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::v4::session::Refusal;
    use bytes::Bytes;
    use iroh::endpoint::{ApplicationClose, VarInt};
    use nesprotocol::v4::clock::ClockProbe;
    use nesprotocol::v4::control::{
        AUDIO_LAYOUT_STEREO, CaptureSources, DecodedControl, WindowInfo, WindowRole,
        decode_control_message,
    };
    use nesprotocol::v4::errors::INVALID_PROFILE;
    use nesprotocol::v4::fec::{FEC_SCHEME_RS, FecParams};
    use nesprotocol::v4::ids::WIRE_VERSION;
    use nesprotocol::v4::input::CONTROL_REJECT_TIMEOUT;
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
                group_count: 1,
                group_index: 0,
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
                received_packets: 3,
                longest_burst: 0,
                unrecoverable_frames: 0,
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
            .outputs
    }

    /// Feed one host control message and insist it is metadata only.
    fn feed_meta(session: &mut ClientSession, message: ControlMessage) {
        assert!(
            feed(session, message).is_empty(),
            "metadata control emits no output"
        );
    }

    /// Apply one datagram exactly as `next` does and return the media it
    /// produced, in order.
    fn media_events(session: &mut ClientSession, datagram: Vec<u8>) -> Vec<V4Event> {
        let outputs = session
            .handle(ClientInput::MediaDatagram(datagram))
            .expect("a well-formed datagram never ends the session")
            .outputs;
        partition_outputs(outputs).1
    }

    /// A catalog change is an event the presentation can act on, in the order
    /// the host sent it, and it never turns into a subscription by itself.
    #[tokio::test]
    async fn catalog_changes_are_returned_as_events() {
        let mut session = ClientSession::new(profile());
        let (tx, mut rx) = mpsc::channel(8);
        let mut pending = VecDeque::new();

        let opened = ControlMessage::WindowOpened(window(7));
        let changed = ControlMessage::WindowChanged(WindowInfo {
            title: "renamed".to_owned(),
            ..window(7)
        });
        let primary = ControlMessage::PrimaryChanged(Some(7));
        let closed = ControlMessage::WindowClosed(7);

        for message in [
            opened.clone(),
            changed.clone(),
            primary.clone(),
            closed.clone(),
        ] {
            let frame = frame_for(&message).expect("the message frames");
            assert_eq!(
                step_control(&mut session, &tx, &mut pending, ControlItem::Frame(frame))
                    .await
                    .expect("a catalog frame is accepted"),
                None,
                "a catalog change is an event, not the end of a wait"
            );
        }

        let events: Vec<V4Event> = std::iter::from_fn(|| pending.pop_front()).collect();
        assert_eq!(
            events,
            vec![
                V4Event::Catalog(opened),
                V4Event::Catalog(changed),
                V4Event::Catalog(primary),
                V4Event::Catalog(closed),
            ],
            "every catalog message is returned, in wire order"
        );
        assert!(
            rx.try_recv().is_err(),
            "catalog metadata subscribes to nothing"
        );
        assert!(!session.catalog().contains(7), "the close was applied");
    }

    /// Lease and input control is not one of the catalog kinds: it must reach
    /// the caller as its own event, and the transport must not apply a grant on
    /// the caller's behalf.
    #[tokio::test]
    async fn host_control_messages_are_returned_as_control_events() {
        let mut session = ClientSession::new(profile());
        let (tx, mut rx) = mpsc::channel(4);
        let mut pending = VecDeque::new();

        let requested = ControlMessage::ControlRequested {
            window: 7,
            request_id: 42,
            requester_label: Some("guest".to_owned()),
        };
        let granted = ControlMessage::ControlGranted {
            window: 7,
            controller_label: None,
            lease: 21,
        };
        let refused = ControlMessage::ControlRejected {
            window: 7,
            request_id: 42,
            reason: CONTROL_REJECT_TIMEOUT,
        };

        for message in [requested.clone(), granted.clone(), refused.clone()] {
            let frame = frame_for(&message).expect("the control message frames");
            assert_eq!(
                step_control(&mut session, &tx, &mut pending, ControlItem::Frame(frame))
                    .await
                    .expect("a control frame is accepted"),
                None,
                "a control message is an event, not the end of a wait"
            );
        }

        let events: Vec<V4Event> = std::iter::from_fn(|| pending.pop_front()).collect();
        assert_eq!(
            events,
            vec![
                V4Event::Control(requested),
                V4Event::Control(granted),
                V4Event::Control(refused),
            ],
            "the request id, grant and refusal all reach the caller in wire order"
        );
        assert_eq!(
            session.input_lease(7),
            None,
            "the transport does not record a grant the caller has not claimed"
        );
        assert!(
            rx.try_recv().is_err(),
            "a surfaced control message is not echoed to the host"
        );
    }

    /// A host refusal is a status, not one of the four catalog messages. The
    /// transport takes it after applying the frame and delivers it once as
    /// `Refused`; no later poll can see and re-apply the same status.
    #[tokio::test]
    async fn a_host_refusal_is_returned_once_as_an_event() {
        let mut session = ClientSession::new(profile());
        let (tx, mut rx) = mpsc::channel(4);
        let mut pending = VecDeque::new();
        let message = ControlMessage::Error {
            code: INVALID_PROFILE,
            message: "the profile is invalid".to_owned(),
        };
        let frame = frame_for(&message).expect("the refusal frames");

        assert_eq!(
            step_control(&mut session, &tx, &mut pending, ControlItem::Frame(frame))
                .await
                .expect("a refusal frame is accepted"),
            None,
            "the refusal is queued as an event, not returned from the step"
        );

        assert_eq!(
            pending.pop_front(),
            Some(V4Event::Refused(HostRefusal {
                refusal: Refusal::InvalidProfile,
                message: "the profile is invalid".to_owned(),
                window: None,
            })),
            "the refusal is the frame's event"
        );
        assert!(pending.is_empty(), "the status is delivered exactly once");
        assert!(
            session.take_status().is_none(),
            "the transport consumed the status"
        );
        assert!(
            rx.try_recv().is_err(),
            "a refusal is a status, not an echoed control message"
        );
    }

    /// The close can race a refusal frame. The drained frame's refusal is
    /// returned before the clean close, not lost.
    #[tokio::test]
    async fn a_refusal_queued_before_a_clean_close_is_returned_first() {
        let mut session = ClientSession::new(profile());
        let (tx, mut rx) = mpsc::channel(4);
        let message = ControlMessage::Error {
            code: INVALID_PROFILE,
            message: "the profile is invalid".to_owned(),
        };
        tx.send(ControlItem::Frame(
            frame_for(&message).expect("the refusal frames"),
        ))
        .await
        .expect("queued");
        tx.send(ControlItem::Eof).await.expect("queued");
        drop(tx);
        let mut pending = VecDeque::new();

        let event = finish_clean_close(&mut session, &mut rx, &mut pending)
            .await
            .expect("a clean close is not an error");

        assert!(
            matches!(
                event,
                V4Event::Refused(ref status)
                    if status.refusal == Refusal::InvalidProfile
                        && status.message == "the profile is invalid"
            ),
            "the refusal is returned before Closed"
        );
        assert!(pending.is_empty(), "nothing else was queued");
        assert!(
            session.take_status().is_none(),
            "the transport consumed the status"
        );
    }

    /// A close for the selected window is reported to the presentation, and the
    /// subscription is retired. Selection intent remains, so a reopen can be
    /// subscribed again by the core.
    #[tokio::test]
    async fn a_closed_selected_window_is_reported() {
        let mut session = ClientSession::new(profile());
        let (tx, _rx) = mpsc::channel(8);
        let mut pending = VecDeque::new();

        let opened = ControlMessage::WindowOpened(window(7));
        step_control(
            &mut session,
            &tx,
            &mut pending,
            ControlItem::Frame(frame_for(&opened).expect("the open frames")),
        )
        .await
        .expect("the open is accepted");
        assert_eq!(
            session.select(7),
            vec![ClientOutput::Subscribe {
                window: 7,
                profile: profile(),
            }],
            "the selected window subscribes"
        );

        let closed = ControlMessage::WindowClosed(7);
        step_control(
            &mut session,
            &tx,
            &mut pending,
            ControlItem::Frame(frame_for(&closed).expect("the close frames")),
        )
        .await
        .expect("the close is accepted");

        let events: Vec<V4Event> = std::iter::from_fn(|| pending.pop_front()).collect();
        assert_eq!(
            events,
            vec![V4Event::Catalog(opened), V4Event::Catalog(closed)],
            "the close of the selected window is reported, not swallowed"
        );
        assert!(
            session.subscription(7).is_none(),
            "the closed window's subscription is retired"
        );
        assert!(
            session.is_selected(7),
            "selection intent survives so a reopen can subscribe again"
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
        let control = ClientOutput::Control(ControlMessage::ControlRequest { window: 7 });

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
            (control, ControlMessage::ControlRequest { window: 7 }),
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
                .outputs
                .is_empty(),
            "catalog metadata alone emits no control"
        );
        assert!(unselected.catalog().contains(7), "the session saw the open");

        let mut selected = ClientSession::new(profile());
        assert!(
            selected.select(7).is_empty(),
            "the window is not open yet, so selection emits nothing"
        );
        assert!(
            accept_control_frame(&mut selected, &frame)
                .expect("a whole frame is accepted")
                .outputs
                .is_empty(),
            "catalog metadata never subscribes by itself"
        );
        assert_eq!(
            selected.resubscribe(7),
            vec![ClientOutput::Subscribe {
                window: 7,
                profile: profile(),
            }],
            "the run loop subscribes after the open"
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

        let events = media_events(&mut session, datagram);
        assert_eq!(events.len(), 1, "one datagram, one media event");
        let event = events.into_iter().next().expect("an assigned stream");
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
        assert!(
            media_events(&mut session, stray).is_empty(),
            "a stray datagram produces no event"
        );
        assert_eq!(session.ignored_media_datagrams(), 1);
    }

    /// A clean close and a broken stream are different outcomes, not two
    /// spellings of `Closed`.
    #[test]
    fn a_clean_close_is_closed_and_a_reset_is_an_error() {
        let clean = ConnectionError::ApplicationClosed(ApplicationClose {
            error_code: VarInt::from_u32(0),
            reason: Bytes::from_static(b"done"),
        });
        assert!(is_clean_close(&clean), "the host closed on purpose");
        assert!(
            is_clean_close(&ConnectionError::LocallyClosed),
            "this side closed on purpose"
        );
        assert!(
            !is_clean_close(&ConnectionError::Reset),
            "a reset is a break"
        );
        assert!(
            !is_clean_close(&ConnectionError::TimedOut),
            "a timeout is a break"
        );

        assert!(
            matches!(
                control_stream_end(ReadError::ConnectionLost(clean)),
                ControlItem::Eof
            ),
            "a clean application close ends the control stream"
        );
        match control_stream_end(ReadError::Reset(VarInt::from_u32(7))) {
            ControlItem::Failed(error) => assert!(error.to_string().contains("reset")),
            other => panic!("a stream reset must be a failure, got {other:?}"),
        }
        assert!(
            matches!(
                control_stream_end(ReadError::ClosedStream),
                ControlItem::Failed(_)
            ),
            "a closed stream is not an EOF"
        );
    }

    /// The decision step `next` uses: EOF is `Closed`, a failure is `Err`.
    #[tokio::test]
    async fn eof_is_closed_and_a_reader_failure_is_an_error() {
        let mut session = ClientSession::new(profile());
        let (tx, _rx) = mpsc::channel(4);
        let mut pending = VecDeque::new();

        assert_eq!(
            step_control(&mut session, &tx, &mut pending, ControlItem::Eof)
                .await
                .expect("EOF is not an error"),
            Some(V4Event::Closed)
        );
        assert!(pending.is_empty());

        let error = step_control(
            &mut session,
            &tx,
            &mut pending,
            ControlItem::Failed(anyhow::anyhow!("control framing lost")),
        )
        .await
        .expect_err("a reader failure is an error, not a close");
        assert!(error.to_string().contains("control framing lost"));
    }

    /// A frame's control response is enqueued whole for the writer; nothing in
    /// `next` touches the stream.
    #[tokio::test]
    async fn a_control_frame_is_written_through_the_queue_not_the_stream() {
        let mut session = ClientSession::new(profile());
        assert!(session.select(7).is_empty(), "the window is not open yet");
        let (tx, mut rx) = mpsc::channel(4);
        let mut pending = VecDeque::new();
        let frame = frame_for(&ControlMessage::WindowOpened(window(7))).expect("one frame");

        assert_eq!(
            step_control(&mut session, &tx, &mut pending, ControlItem::Frame(frame))
                .await
                .expect("a whole frame is accepted"),
            None
        );
        assert_eq!(
            pending.pop_front(),
            Some(V4Event::Catalog(ControlMessage::WindowOpened(window(7)))),
            "catalog metadata is an event, not media, and the open completes the selection"
        );
        assert!(
            pending.is_empty(),
            "catalog metadata produces no media after its event"
        );
        assert!(
            rx.try_recv().is_err(),
            "catalog metadata never enqueues a Subscribe"
        );

        // The run loop owns the Subscribe: after applying the open it asks the
        // session for it and writes that one frame through the queue.
        let outputs = session.resubscribe(7);
        let control: Vec<ControlMessage> = outputs.iter().filter_map(control_message).collect();
        assert_eq!(control.len(), 1, "one Subscribe for the selected window");
        enqueue_control(&tx, control)
            .await
            .expect("the writer queue takes the whole frame");

        let queued = rx.try_recv().expect("the subscribe was enqueued");
        let (envelope_bytes, consumed) =
            decode_control_frame(&queued).expect("a whole frame, never a prefix");
        assert_eq!(consumed, queued.len());
        match decode_control_message(&decode_envelope(envelope_bytes).expect("an envelope"))
            .expect("a known message")
        {
            DecodedControl::Message(ControlMessage::Subscribe { window: 7, .. }) => {}
            other => panic!("expected the subscribe, got {other:?}"),
        }
    }

    /// One input can produce several outputs; the partition keeps every media
    /// event in order and never turns one into a control message.
    #[test]
    fn outputs_are_partitioned_without_dropping_media_or_mixing_kinds() {
        let outputs = vec![
            frame_output(),
            ClientOutput::Unsubscribe { window: 7 },
            audio_output(),
            ClientOutput::BitrateUpdate {
                window: 7,
                kbps: 1_000,
            },
        ];

        let (control, media) = partition_outputs(outputs);
        assert_eq!(control.len(), 2, "both control outputs are kept");
        assert!(matches!(
            control[0],
            ControlMessage::Unsubscribe { window: 7 }
        ));
        assert!(matches!(
            control[1],
            ControlMessage::BitrateUpdate {
                window: 7,
                bitrate_kbps: 1_000
            }
        ));
        assert_eq!(media.len(), 2, "both media outputs are kept, in order");
        assert!(matches!(
            media[0],
            V4Event::Frame {
                window: 7,
                stream: 9,
                ..
            }
        ));
        assert!(matches!(media[1], V4Event::Audio { stream: 11, .. }));
    }

    /// A clean datagram close drains the control frames the reader already
    /// queued, so the outcome does not depend on which select branch won.
    #[tokio::test]
    async fn queued_control_frames_are_drained_before_closed() {
        let mut session = ClientSession::new(profile());
        let (tx, mut rx) = mpsc::channel(4);
        let frame = frame_for(&ControlMessage::WindowOpened(window(7))).expect("one frame");
        tx.send(ControlItem::Frame(frame)).await.expect("queued");
        tx.send(ControlItem::Eof).await.expect("queued");
        drop(tx);

        let mut pending: VecDeque<V4Event> = partition_outputs(vec![audio_output()]).1.into();

        assert_eq!(
            finish_clean_close(&mut session, &mut rx, &mut pending)
                .await
                .expect("a clean close is not an error"),
            partition_outputs(vec![audio_output()])
                .1
                .into_iter()
                .next()
                .expect("one audio event"),
            "media queued before the close is returned before Closed"
        );
        assert!(
            session.catalog().contains(7),
            "the frame that beat the close was applied"
        );
    }

    /// A failure while draining is still a failure.
    #[tokio::test]
    async fn a_failure_while_draining_is_an_error() {
        let mut session = ClientSession::new(profile());
        let (tx, mut rx) = mpsc::channel(2);
        tx.send(ControlItem::Failed(anyhow::anyhow!("stream reset")))
            .await
            .expect("queued");
        drop(tx);
        let mut pending = VecDeque::new();

        let error = finish_clean_close(&mut session, &mut rx, &mut pending)
            .await
            .expect_err("a reset during the drain is not a clean close");
        assert!(error.to_string().contains("stream reset"));
    }

    /// A dead writer is reported as an error rather than queueing into it.
    #[tokio::test]
    async fn a_stopped_writer_is_an_error() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let error = enqueue_control(&tx, vec![ControlMessage::Unsubscribe { window: 7 }])
            .await
            .expect_err("no writer, no send");
        assert!(error.to_string().contains("writer"));
    }

    /// Cancelling an enqueue leaves the queue with whole frames only: the frame
    /// that was already there decodes start to finish, and the cancelled one is
    /// absent rather than half-written.
    #[tokio::test]
    async fn a_cancelled_enqueue_cannot_tear_a_frame() {
        let (tx, mut rx) = mpsc::channel(1);
        let first = frame_for(&ControlMessage::Unsubscribe { window: 7 }).expect("one frame");
        let first_len = first.len();
        tx.send(first).await.expect("the queue is empty");

        let cancelled = tokio::time::timeout(
            Duration::from_millis(20),
            enqueue_control(
                &tx,
                vec![ControlMessage::Subscribe {
                    window: 7,
                    profile: profile(),
                }],
            ),
        )
        .await;
        assert!(cancelled.is_err(), "the second enqueue waits for room");

        let queued = rx.try_recv().expect("the first frame is still queued");
        assert_eq!(queued.len(), first_len);
        let (_, consumed) = decode_control_frame(&queued).expect("a whole frame");
        assert_eq!(consumed, queued.len(), "no torn prefix");
    }

    /// Once a clean close is observed, queued media is returned first and every
    /// later call is `Closed` — not a spurious reader-channel error.
    #[test]
    fn pending_media_precedes_closed_and_closed_is_sticky() {
        let mut pending = VecDeque::new();
        assert_eq!(ready_event(&mut pending, false), None);

        let frame = partition_outputs(vec![frame_output()])
            .1
            .pop()
            .expect("one frame event");
        pending.push_back(frame.clone());
        assert_eq!(ready_event(&mut pending, true), Some(frame));
        assert_eq!(ready_event(&mut pending, true), Some(V4Event::Closed));
        assert_eq!(
            ready_event(&mut pending, true),
            Some(V4Event::Closed),
            "a finished session stays finished"
        );
        assert_eq!(
            ready_event(&mut pending, false),
            None,
            "without a close the caller waits for the wire"
        );
    }
}
