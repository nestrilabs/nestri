//! Several clients on one host: one owner task, one connection task per peer.
//!
//! Plan 2A's server loop owned [`V4Host`](super::host::V4Host) *and* the one
//! connection, so a second peer could only be refused. The host itself is
//! deliberately not `Send` (its sessions hold encoder factories that may borrow
//! thread-local GPU state), so the host stays in one task — but the connection
//! does not have to. This module is the other half of that split:
//!
//! - [`ClientTable`] names each accepted connection and holds its two queues.
//!   The owner routes control and media by [`ClientId`] and never waits.
//! - [`serve_client`] owns one [`Connection`]: it performs the wire handshake,
//!   forwards every control envelope to the owner as [`V4Event::Control`],
//!   writes only this client's control outputs and whole media frames, and
//!   reports its exit as [`V4Event::ClientGone`].
//!
//! # Why media is queued in frames
//!
//! A frame reaches the owner as one [`V4Output::Video`](super::host::V4Output)
//! per packet, and a 1080p keyframe is routinely tens to hundreds of packets. A
//! queue of packet slots would overflow inside a single frame for a client that
//! is keeping up, and a decoder cannot use a frame with packets missing. So the
//! media queue's item is a whole frame: one slot whatever its packet count, and
//! an overflow drops one frame rather than shredding it. Control has its own
//! queue so a control frame never waits behind a frame's datagrams.
//!
//! Window IPC is the owner's: a connection task writes only client traffic.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use iroh::endpoint::{Connection, RecvStream, SendStream};
use nesprotocol::v4::ids::ClientId;
use nesprotocol::v4::media::MAX_MEDIA_DATAGRAM_BYTES;
use tokio::sync::mpsc;

use super::host::{CONTROL_STREAM_TIMEOUT, ClientOutput, V4Event, read_control, write_control};

/// How many control outputs one client's connection may have queued.
///
/// One catalog burst is one `WindowOpened` per catalogued window, emitted in a
/// single await-free pass. This is sized for a burst of up to 256 windows; a
/// larger catalog is a host configuration error, not a per-client overflow, and
/// a client that outruns even this closes with [`CLOSE_OVERLOADED`] rather than
/// blocking the owner. A full control queue is not recoverable by dropping the
/// message — the client would wait for a frame that never comes — so it closes
/// that client instead.
pub const CLIENT_CONTROL_QUEUE: usize = 256;

/// How many whole media frames one client's connection may have queued.
///
/// One frame is one slot whatever its packet count, so this is how far behind
/// real time a client may fall before it starts losing pictures: four frames is
/// a short burst of latency, not a second of buffering.
pub const CLIENT_MEDIA_FRAMES: usize = 4;

/// The application close code for a connection the host stopped writing to
/// because the client stopped reading.
///
/// A control output that cannot be queued closes the client, and the peer is
/// told why: a normal (zero) close would read as "the host finished", which is
/// the one thing that did not happen.
pub const CLOSE_OVERLOADED: u32 = 0x13;

/// One client's queues and the code its connection task closes with.
#[derive(Debug)]
pub struct ClientHandle {
    /// Control frames: catalog, subscriptions, refusals and closes.
    pub control: mpsc::Sender<ClientOutput>,
    /// Whole media frames, in order; each item is one frame's datagrams.
    pub media: mpsc::Sender<Vec<Vec<u8>>>,
    /// Why the owner took this client's queues away, if it did.
    ///
    /// The owner writes it before dropping the handle; the connection task reads
    /// it once both queues have closed and closes with it. Zero is a normal end.
    pub close_code: Arc<AtomicU32>,
}

impl ClientHandle {
    /// A handle for `control` and `media`, with no close code recorded.
    pub fn new(control: mpsc::Sender<ClientOutput>, media: mpsc::Sender<Vec<Vec<u8>>>) -> Self {
        Self {
            control,
            media,
            close_code: Arc::new(AtomicU32::new(0)),
        }
    }
}

/// The ids the owner has handed out and the queues each one writes from.
///
/// The owner task is the only holder: [`Self::route`] and [`Self::route_media`]
/// are synchronous and never await, so routing an event's outputs cannot stall
/// the loop on one client.
#[derive(Debug)]
pub struct ClientTable {
    /// The id the next accepted connection gets. Never zero: zero is the
    /// session layer's "no client", and a real client that answers to it would
    /// make every unnamed output look addressed.
    next: ClientId,
    /// One live connection's queues. A missing entry means the client is gone:
    /// the owner removed it, or its connection task already exited.
    clients: BTreeMap<ClientId, ClientHandle>,
}

impl Default for ClientTable {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientTable {
    /// An empty table; the first [`Self::insert`] hands out
    /// [`V4_CLIENT`](super::host::V4_CLIENT).
    pub fn new() -> Self {
        Self {
            next: super::host::V4_CLIENT,
            clients: BTreeMap::new(),
        }
    }

    /// Name a new connection and take its handle.
    ///
    /// Ids are handed out in order and wrap at the type's width; zero is
    /// skipped so a client is always nameable.
    pub fn insert(&mut self, handle: ClientHandle) -> ClientId {
        let client = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        self.clients.insert(client, handle);
        client
    }

    /// Queue one control output for `client`.
    ///
    /// `false` when the client is gone or its control queue is full. A full
    /// control queue closes the client: the message cannot be dropped without
    /// leaving the peer waiting, so the table records [`CLOSE_OVERLOADED`] for
    /// its connection task and removes the entry, which ends both queues.
    /// Neither case ever waits here.
    pub fn route(&mut self, client: ClientId, output: ClientOutput) -> bool {
        let queued = match self.clients.get(&client) {
            Some(handle) => handle.control.try_send(output),
            None => return false,
        };
        match queued {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!(%client, "closing a v4 client whose control queue is full");
                self.set_close_code(client, CLOSE_OVERLOADED);
                self.remove(client);
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.remove(client);
                false
            }
        }
    }

    /// Queue one whole media frame for `client`.
    ///
    /// One frame is one slot however many packets it has, so the queue can never
    /// overflow *inside* a frame. A full queue drops only this frame: media is
    /// disposable per picture, and the client stays connected for the next one.
    /// `false` when the frame was dropped, either way.
    pub fn route_media(&mut self, client: ClientId, frame: Vec<Vec<u8>>) -> bool {
        let queued = match self.clients.get(&client) {
            Some(handle) => handle.media.try_send(frame),
            None => return false,
        };
        match queued {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => false,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.remove(client);
                false
            }
        }
    }

    /// Whether `client` still has live queues.
    ///
    /// After a failed [`Self::route_media`] this separates "full" (the entry is
    /// still there) from "gone" (it is not), which is what the caller's log
    /// depends on.
    pub fn contains(&self, client: ClientId) -> bool {
        self.clients.contains_key(&client)
    }

    /// Forget `client`. Idempotent: `ClientGone` for a client the owner already
    /// removed is not an error.
    ///
    /// Dropping the handle is also how the owner closes a connection it cannot
    /// reach: both queues end, and the connection task closes — with
    /// [`Self::set_close_code`]'s code if one was recorded.
    pub fn remove(&mut self, client: ClientId) {
        self.clients.remove(&client);
    }

    /// Record the code `client`'s connection task closes with once the owner
    /// has taken its queues away. Zero (the default) is a normal close.
    ///
    /// Released so the code is visible to the connection task through the queue
    /// drop that follows: the task reads it with `Acquire` when both queues
    /// close, and the drop is the signal that the write happened.
    pub fn set_close_code(&mut self, client: ClientId, code: u32) {
        if let Some(handle) = self.clients.get(&client) {
            handle.close_code.store(code, Ordering::Release);
        }
    }
}

/// Why a served connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// The client, its control stream or the transport ended it, or the owner
    /// dropped the queues.
    Normal,
    /// The host refused this client's control traffic; close with a code.
    Unreadable {
        /// The non-zero application close code.
        code: u32,
        /// Why, for the peer's log.
        reason: &'static str,
    },
}

/// Serve one accepted connection until it ends.
///
/// The client opens the control stream and writes its `Hello` on it; the host
/// accepts that stream. A bidi stream is not visible to the peer until its
/// first byte arrives, so a host-opened stream would leave the client's
/// `accept_bi` waiting for a message the host is waiting for the client to
/// send. Reads run on their own task because a frame read is several awaits and
/// a cancellation halfway through would lose the stream's framing for every
/// later message.
///
/// This task never touches [`V4Host`](super::host::V4Host): control bytes are
/// the owner's input, and everything written here came out of this client's own
/// queues. Control and media are selected separately, control first, so a
/// control frame is never blocked behind a frame's datagrams. Every path out
/// closes the connection and tells the owner the client is gone, so the owner
/// retires exactly this client's sessions.
pub async fn serve_client(
    connection: Connection,
    client: ClientId,
    events: mpsc::Sender<V4Event>,
    mut control: mpsc::Receiver<ClientOutput>,
    mut media: mpsc::Receiver<Vec<Vec<u8>>>,
    close_code: Arc<AtomicU32>,
) {
    let mut end = End::Normal;
    if let Some((mut send, mut recv)) = accept_control(&connection, client).await {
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
                        tracing::warn!(%client, "v4 control stream read failed: {error}");
                        break;
                    }
                }
            }
        });

        let mut control_open = true;
        let mut media_open = true;
        end = loop {
            tokio::select! {
                // Control before media whenever both are ready: a
                // `StreamAssigned` the owner queued before a frame must reach
                // the client before that frame's datagrams, and no control
                // frame may wait behind media.
                biased;
                message = control.recv(), if control_open => {
                    match message {
                        Some(ClientOutput::Control(bytes)) => {
                            match tokio::time::timeout(
                                CONTROL_STREAM_TIMEOUT,
                                write_control(&mut send, &bytes),
                            )
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(error)) => {
                                    tracing::warn!(%client, "v4 control stream write failed: {error}");
                                    break End::Normal;
                                }
                                Err(_) => {
                                    // A client that stops reading its stream
                                    // must not pin the connection behind an
                                    // await that never completes.
                                    tracing::warn!(
                                        %client,
                                        timeout_ms = CONTROL_STREAM_TIMEOUT.as_millis(),
                                        "v4 control write made no progress; ending the session"
                                    );
                                    break End::Normal;
                                }
                            }
                        }
                        // The host already logged the reason. Closing here is
                        // what tells the peer why instead of letting it see a
                        // stream that went quiet.
                        Some(ClientOutput::Close { code, reason }) => {
                            break End::Unreadable { code, reason };
                        }
                        // The owner never puts media on the control queue; if a
                        // caller ever does, write the frame rather than drop
                        // it.
                        Some(ClientOutput::VideoFrame(packets)) => {
                            send_frame(&connection, client, packets);
                        }
                        // The owner routes audio to the media queue, but a
                        // caller that put it on the control queue still gets it
                        // written as a datagram rather than dropped.
                        Some(ClientOutput::Audio(datagram)) => {
                            send_frame(&connection, client, vec![datagram]);
                        }
                        None => {
                            // No control output can arrive any more. Media may
                            // still be queued; the loop ends when both are done.
                            control_open = false;
                            if !media_open {
                                break End::Normal;
                            }
                        }
                    }
                }
                frame = media.recv(), if media_open => {
                    match frame {
                        Some(packets) => send_frame(&connection, client, packets),
                        None => {
                            media_open = false;
                            if !control_open {
                                break End::Normal;
                            }
                        }
                    }
                }
                message = control_rx.recv() => {
                    let Some(bytes) = message else {
                        // The reader ended: EOF, a framing refusal, or a
                        // connection that closed. A stream session without its
                        // control half is stuck, not degraded.
                        tracing::warn!(%client, "v4 control stream ended; ending the session");
                        break End::Normal;
                    };
                    if events
                        .send(V4Event::Control { client, bytes })
                        .await
                        .is_err()
                    {
                        // The owner is gone; no one will answer this client.
                        break End::Normal;
                    }
                }
                _ = connection.closed() => break End::Normal,
            }
        };

        reader.abort();
        let _ = send.finish();
    }

    // Say goodbye before the socket goes away: the owner is the only one that
    // can retire this client's subscriptions, and it must do so while the
    // compositor is still reachable. This also removes the table entry for a
    // connection that never completed its handshake.
    let _ = events.send(V4Event::ClientGone(client)).await;
    match end {
        End::Unreadable { code, reason } => connection.close(code.into(), reason.as_bytes()),
        End::Normal => match close_code.load(Ordering::Acquire) {
            0 => connection.close(0u32.into(), b"v4 session ended"),
            code => connection.close(code.into(), b"client output overloaded"),
        },
    }
}

/// Send one frame's datagrams, in packet order.
///
/// `CaptureLoop` cuts payloads to the wire's `MAX_MEDIA_PAYLOAD`, so a datagram
/// is at most `MAX_MEDIA_DATAGRAM_BYTES`. Anything larger is a packetisation
/// bug, and one QUIC refuses before path MTU discovery (`TooLarge`) — which
/// would look like ordinary loss. Name it and keep the rest of the frame.
fn send_frame(connection: &Connection, client: ClientId, packets: Vec<Vec<u8>>) {
    for datagram in packets {
        if datagram.len() > MAX_MEDIA_DATAGRAM_BYTES {
            tracing::error!(
                %client,
                bytes = datagram.len(),
                budget = MAX_MEDIA_DATAGRAM_BYTES,
                "dropping an oversized v4 media datagram; the payload split is wrong"
            );
            continue;
        }
        if let Err(error) = connection.send_datagram(datagram.into()) {
            tracing::warn!(%client, "dropping a v4 media datagram: {error}");
        }
    }
}

/// Accept the client's control stream, bounded, or close the connection.
///
/// Returns `None` after logging and closing: a peer that never opens a stream
/// or drops before it does is a dead probe, not a host failure. The caller
/// still reports the client as gone so the owner forgets the id.
async fn accept_control(
    connection: &Connection,
    client: ClientId,
) -> Option<(SendStream, RecvStream)> {
    match tokio::time::timeout(CONTROL_STREAM_TIMEOUT, connection.accept_bi()).await {
        Ok(Ok(stream)) => Some(stream),
        Ok(Err(error)) => {
            tracing::warn!(%client, "v4 client opened no control stream: {error}");
            None
        }
        Err(_) => {
            tracing::warn!(
                %client,
                timeout_ms = CONTROL_STREAM_TIMEOUT.as_millis(),
                "v4 client did not open a control stream in time"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A handle plus the receivers its connection task would hold.
    fn channels(
        control: usize,
        media: usize,
    ) -> (
        ClientHandle,
        mpsc::Receiver<ClientOutput>,
        mpsc::Receiver<Vec<Vec<u8>>>,
    ) {
        let (control_tx, control_rx) = mpsc::channel(control);
        let (media_tx, media_rx) = mpsc::channel(media);
        (
            ClientHandle::new(control_tx, media_tx),
            control_rx,
            media_rx,
        )
    }

    #[test]
    fn each_connection_gets_a_distinct_nonzero_client_id() {
        let mut table = ClientTable::new();
        let (a, _, _) = channels(4, 4);
        let (b, _, _) = channels(4, 4);
        let (c, _, _) = channels(4, 4);
        assert_ne!(table.insert(a), table.insert(b));
        assert_ne!(table.insert(c), 0);
    }

    /// One frame occupies one media slot however many packets it carries: this
    /// is the regression the packet-slot queue failed.
    #[test]
    fn a_whole_frame_is_one_slot_and_cannot_be_shredded() {
        let mut table = ClientTable::new();
        let (handle, _control_rx, mut media_rx) = channels(4, 2);
        let id = table.insert(handle);
        let frame: Vec<Vec<u8>> = (0..200).map(|n| vec![n as u8]).collect();

        assert!(table.route_media(id, frame.clone()));
        assert_eq!(
            media_rx.try_recv().expect("the frame").len(),
            200,
            "all 200 packets are in one slot"
        );
        // The slot is free again: the 200-packet frame cost one of the two.
        assert!(table.route_media(id, vec![vec![1]]));
    }

    /// A full media queue costs one frame and nothing else: the client stays
    /// registered and its control queue is untouched.
    #[test]
    fn a_full_media_queue_drops_one_frame_and_keeps_the_client() {
        let mut table = ClientTable::new();
        let (one, mut one_control, mut one_media) = channels(4, 1);
        let (two, _two_control, _two_media) = channels(4, 4);
        let one_id = table.insert(one);
        let two_id = table.insert(two);

        assert!(table.route_media(one_id, vec![vec![1]]));
        assert!(!table.route_media(one_id, vec![vec![2]]));
        assert!(
            table.contains(one_id),
            "a dropped frame is not a dropped client"
        );
        assert!(table.route(one_id, ClientOutput::Control(vec![1])));

        assert_eq!(
            one_media.try_recv().expect("the queued frame"),
            vec![vec![1]]
        );
        assert_eq!(
            one_control.try_recv().expect("the queued control"),
            ClientOutput::Control(vec![1])
        );
        assert!(table.contains(two_id));
    }

    /// A full control queue closes that client — with a code its connection can
    /// report — and only that client.
    #[test]
    fn a_full_control_queue_closes_only_that_client() {
        let mut table = ClientTable::new();
        let (one, mut one_control, _) = channels(1, 4);
        let (two, _two_control, mut two_media) = channels(4, 4);
        let one_id = table.insert(one);
        let two_id = table.insert(two);
        let one_code = Arc::clone(&table.clients[&one_id].close_code);

        assert!(table.route(one_id, ClientOutput::Control(vec![1])));
        assert!(!table.route(one_id, ClientOutput::Control(vec![2])));
        assert!(
            !table.contains(one_id),
            "an overflowing client is closed, not left queueing"
        );
        assert_eq!(
            one_code.load(Ordering::Acquire),
            CLOSE_OVERLOADED,
            "the peer learns why instead of seeing a clean close"
        );
        assert_eq!(
            one_control.try_recv().expect("the queued control"),
            ClientOutput::Control(vec![1])
        );

        assert!(table.contains(two_id), "the other client is untouched");
        assert!(table.route(two_id, ClientOutput::Control(vec![3])));
        assert!(table.route_media(two_id, vec![vec![9]]));
        assert!(two_media.try_recv().is_ok());
    }

    /// A catalog replay is one `WindowOpened` per catalogued window, queued in a
    /// single await-free pass. A supported catalog must not overflow the control
    /// queue and close the client it is describing: at the old 16-slot depth the
    /// seventeenth window did exactly that.
    #[test]
    fn a_catalog_burst_of_250_windows_fits_the_control_queue() {
        let mut table = ClientTable::new();
        let (one, mut one_control, _one_media) =
            channels(CLIENT_CONTROL_QUEUE, CLIENT_MEDIA_FRAMES);
        let (two, _two_control, _two_media) = channels(CLIENT_CONTROL_QUEUE, CLIENT_MEDIA_FRAMES);
        let one_id = table.insert(one);
        let two_id = table.insert(two);

        // The replay run: every window's `WindowOpened`, with no await between.
        for n in 0..250 {
            assert!(
                table.route(one_id, ClientOutput::Control(vec![n as u8])),
                "window {n} was not queued"
            );
        }
        assert!(
            table.contains(one_id),
            "a supported catalog burst does not close the client it describes"
        );

        // Filling the queue to capacity is still fine; only the output past it
        // is a client that stopped reading.
        for _ in 250..CLIENT_CONTROL_QUEUE {
            assert!(table.route(one_id, ClientOutput::Control(vec![0])));
        }
        assert!(
            table.contains(one_id),
            "a full queue is not yet an overflow"
        );
        assert!(!table.route(one_id, ClientOutput::Control(vec![0])));
        assert!(!table.contains(one_id), "the overflowing client is closed");
        assert!(table.contains(two_id), "no other client is touched");

        // Every one of the 256 outputs is still there, in order.
        for n in 0..250u8 {
            assert_eq!(
                one_control.try_recv().expect("a queued catalog entry"),
                ClientOutput::Control(vec![n])
            );
        }
        for _ in 250..CLIENT_CONTROL_QUEUE {
            assert_eq!(
                one_control.try_recv().expect("a queued filler"),
                ClientOutput::Control(vec![0])
            );
        }
        assert!(one_control.try_recv().is_err());
    }

    /// A connection task that exits drops its receivers; the table must not keep
    /// a handle that can never be written to, and the next client must still be
    /// nameable.
    #[test]
    fn a_client_whose_receivers_are_dropped_is_forgotten() {
        let mut table = ClientTable::new();
        let (handle, control_rx, media_rx) = channels(4, 4);
        let id = table.insert(handle);
        drop(control_rx);
        drop(media_rx);

        assert!(!table.route(id, ClientOutput::Control(vec![1])));
        assert!(
            !table.contains(id),
            "a dead client is not left in the table"
        );
        let (next, _, _) = channels(4, 4);
        assert_ne!(table.insert(next), id);
    }

    /// The first id is the one Plan 2A gave its single client, so single-client
    /// behaviour (and every test that names `V4_CLIENT`) is unchanged.
    #[test]
    fn the_first_client_keeps_the_single_client_id() {
        let mut table = ClientTable::new();
        let (handle, _, _) = channels(4, 4);
        assert_eq!(table.insert(handle), super::super::host::V4_CLIENT);
    }
}
