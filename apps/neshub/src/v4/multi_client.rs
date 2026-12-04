//! Several clients on one host: one owner task, one connection task per peer.
//!
//! Plan 2A's server loop owned [`V4Host`](super::host::V4Host) *and* the one
//! connection, so a second peer could only be refused. The host itself is
//! deliberately not `Send` (its sessions hold encoder factories that may borrow
//! thread-local GPU state), so the host stays in one task — but the connection
//! does not have to. This module is the other half of that split:
//!
//! - [`ClientTable`] names each accepted connection and holds the sender of its
//!   bounded output queue. The owner routes by [`ClientId`] and never waits.
//! - [`serve_client`] owns one [`Connection`]: it performs the wire handshake,
//!   forwards every control envelope to the owner as [`V4Event::Control`],
//!   writes only the [`ClientOutput`] values its own queue carries, and reports
//!   its exit as [`V4Event::ClientGone`].
//!
//! Window IPC is the owner's: a connection task writes only client traffic.

use std::collections::BTreeMap;
use std::sync::Arc;

use iroh::endpoint::{Connection, RecvStream, SendStream};
use nesprotocol::v4::ids::ClientId;
use nesprotocol::v4::media::MAX_MEDIA_DATAGRAM_BYTES;
use tokio::sync::mpsc;

use super::host::{CONTROL_STREAM_TIMEOUT, ClientOutput, V4Event, read_control, write_control};
use super::window_ipc::WindowIpcServer;

/// How many outputs one client's connection may have queued for writing.
///
/// The owner only ever `try_send`s, so this depth is the isolation budget: a
/// client that stops reading fills its own queue and loses its own traffic,
/// while the owner keeps routing for everyone else. It is deliberately not
/// unbounded — an unbounded queue would turn one dead client into host-wide
/// memory growth.
pub const CLIENT_OUTPUT_QUEUE: usize = 64;

/// The ids the owner has handed out and the queue each one writes from.
///
/// The owner task is the only holder: [`Self::route`] is synchronous and never
/// awaits, so routing an event's outputs cannot stall the loop on one client.
#[derive(Debug)]
pub struct ClientTable {
    /// The id the next accepted connection gets. Never zero: zero is the
    /// session layer's "no client", and a real client that answers to it would
    /// make every unnamed output look addressed.
    next: ClientId,
    /// One live connection's output sender. A missing entry means the client
    /// is gone: its connection task exited and the owner already removed it.
    clients: BTreeMap<ClientId, mpsc::Sender<ClientOutput>>,
}

impl Default for ClientTable {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientTable {
    /// An empty table; the first [`Self::insert`] hands out [`super::host::V4_CLIENT`].
    pub fn new() -> Self {
        Self {
            next: super::host::V4_CLIENT,
            clients: BTreeMap::new(),
        }
    }

    /// Name a new connection and take the sender of its output queue.
    ///
    /// Ids are handed out in order and wrap at the type's width; zero is
    /// skipped so a client is always nameable.
    pub fn insert(&mut self, sender: mpsc::Sender<ClientOutput>) -> ClientId {
        let client = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        self.clients.insert(client, sender);
        client
    }

    /// Queue one output for `client`; `false` when it is gone or its queue is
    /// full.
    ///
    /// A full queue is a per-client condition the caller decides about: media
    /// drops the datagram, control traffic closes that client. Neither ever
    /// waits here. A sender whose receiver is gone is dropped from the table so
    /// a departed connection leaves nothing behind.
    pub fn route(&mut self, client: ClientId, output: ClientOutput) -> bool {
        let Some(sender) = self.clients.get(&client) else {
            return false;
        };
        match sender.try_send(output) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => false,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.clients.remove(&client);
                false
            }
        }
    }

    /// Whether `client` still has a live queue.
    ///
    /// After a failed [`Self::route`] this separates "full" (the entry is
    /// there) from "gone" (it is not), which is what the caller's logging and
    /// close decision depend on.
    pub fn contains(&self, client: ClientId) -> bool {
        self.clients.contains_key(&client)
    }

    /// Forget `client`. Idempotent: `ClientGone` for a client the owner already
    /// removed is not an error.
    ///
    /// Dropping the sender is also how the owner closes a connection it cannot
    /// reach: the connection task sees the end of its queue and closes.
    pub fn remove(&mut self, client: ClientId) {
        self.clients.remove(&client);
    }
}

/// Why a served connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// The client, its control stream or the transport ended it, or the owner
    /// dropped the queue.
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
/// the owner's input, and everything written here came out of this client's
/// own queue. Every path out closes the connection and tells the owner the
/// client is gone, so the owner retires exactly this client's sessions.
pub async fn serve_client(
    connection: Connection,
    client: ClientId,
    events: mpsc::Sender<V4Event>,
    mut outputs: mpsc::Receiver<ClientOutput>,
    // The plan's interface keeps the compositor handle here, but this task must
    // not write window IPC: the owner is the only writer, so the handle is
    // deliberately unused.
    _window: Option<Arc<WindowIpcServer>>,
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

        end = loop {
            tokio::select! {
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
                output = outputs.recv() => {
                    let Some(output) = output else {
                        // The owner dropped this client's sender: it closed the
                        // client (queue overflow) or the host is shutting down.
                        // Nothing more will be written to this connection.
                        tracing::warn!(
                            %client,
                            "v4 client output queue closed; ending the session"
                        );
                        break End::Normal;
                    };
                    match output {
                        ClientOutput::Control(bytes) => {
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
                                    // must not pin the connection's media path
                                    // behind an await that never completes.
                                    tracing::warn!(
                                        %client,
                                        timeout_ms = CONTROL_STREAM_TIMEOUT.as_millis(),
                                        "v4 control write made no progress; ending the session"
                                    );
                                    break End::Normal;
                                }
                            }
                        }
                        ClientOutput::Video(datagram) => {
                            // `CaptureLoop` cuts payloads to the wire's
                            // `MAX_MEDIA_PAYLOAD`, so a datagram is at most
                            // `MAX_MEDIA_DATAGRAM_BYTES`. Anything larger is a
                            // packetisation bug, and one QUIC refuses before
                            // path MTU discovery (`TooLarge`) — which would look
                            // like ordinary loss. Name it, and keep the control
                            // stream the client is negotiating on alive.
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
                        // The host already logged the reason. Closing here is
                        // what tells the peer why instead of letting it see a
                        // stream that went quiet.
                        ClientOutput::Close { code, reason } => {
                            break End::Unreadable { code, reason };
                        }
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
        End::Normal => connection.close(0u32.into(), b"v4 session ended"),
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

    #[test]
    fn each_connection_gets_a_distinct_nonzero_client_id() {
        let mut table = ClientTable::new();
        let (a, _ra) = mpsc::channel(4);
        let (b, _rb) = mpsc::channel(4);
        assert_ne!(table.insert(a), table.insert(b));
        assert_ne!(table.insert(mpsc::channel(4).0), 0);
    }

    #[test]
    fn a_full_or_gone_client_does_not_block_the_table() {
        let mut table = ClientTable::new();
        let (tx, _rx) = mpsc::channel(1);
        let id = table.insert(tx);
        assert!(table.route(id, ClientOutput::Video(vec![1])));
        assert!(!table.route(id, ClientOutput::Video(vec![2])));
        table.remove(id);
        assert!(!table.route(id, ClientOutput::Video(vec![3])));
    }

    /// A connection task that exits drops its receiver; the table must not keep
    /// a sender that can never be written to, and the next client must still be
    /// nameable.
    #[test]
    fn a_client_whose_receiver_is_dropped_is_forgotten() {
        let mut table = ClientTable::new();
        let (tx, rx) = mpsc::channel(4);
        let id = table.insert(tx);
        drop(rx);
        assert!(!table.route(id, ClientOutput::Video(vec![1])));
        assert!(
            !table.contains(id),
            "a dead client is not left in the table"
        );
        assert_ne!(table.insert(mpsc::channel(4).0), id);
    }

    /// The first id is the one Plan 2A gave its single client, so single-client
    /// behaviour (and every test that names `V4_CLIENT`) is unchanged.
    #[test]
    fn the_first_client_keeps_the_single_client_id() {
        let mut table = ClientTable::new();
        assert_eq!(
            table.insert(mpsc::channel(4).0),
            super::super::host::V4_CLIENT
        );
    }
}
