//! The v4 client core: catalog, subscriptions and stream routing.
//!
//! This is the client half of the v4 wire's session state machine. It owns what
//! the client knows — the host's window catalog, which windows this client has
//! selected, and which media stream belongs to which window — and nothing else.
//! There is no transport, no capture, no encoder and no decoder here. Control
//! bytes come in as bytes and media datagrams come in as datagrams; the core
//! turns them into the control messages to send and the frames and audio to
//! hand to a decoder.
//!
//! # Handshake first
//!
//! The core owns the greeting: [`ClientSession::hello`] returns one
//! [`Hello`](ClientOutput::Hello) the first time it is called and nothing
//! after, so a retry cannot greet the host twice. The host refuses a
//! subscription until it has accepted a `Hello`, so a transport calls `hello()`
//! once and sends the result before the first `select`.
//!
//! # Selection and one route table
//!
//! The catalog is metadata only: a `WindowOpened` never subscribes by itself.
//! The caller selects a window with [`ClientSession::select`], and the core
//! emits exactly one [`Subscribe`](ClientOutput::Subscribe) carrying the
//! negotiated profile when that window is already open. A window that is not
//! open yet is only remembered as intent; the caller calls
//! [`ClientSession::resubscribe`] (or rebuilds the session) after the catalog
//! event, because the subscribe must carry the picture size in that event.
//! The host answers with a `StreamAssigned`; only an assignment for a selected
//! window is accepted, and it is the only way a stream becomes routable. A
//! media datagram is then routed by the stream id in its own header to the
//! window that assignment named. Audio is one mix for the session, so an audio
//! stream has no window and is routed to [`ClientOutput::Audio`]. Deselecting a
//! window emits one `Unsubscribe`; a window the host closes retires its route
//! without inventing an unsubscribe.
//!
//! # Errors and unknowns
//!
//! A control kind this build does not define is ignored: [`DecodedControl`]
//! reports it as `Unknown`, and the session leaves its state alone. A *known*
//! control message whose body does not decode is an error, because the peer
//! sent something this build claims to understand and it did not. A media
//! datagram for a stream that was never assigned is counted and ignored — a
//! datagram can arrive after an unsubscribe — and a malformed media datagram is
//! dropped and counted rather than ending the session.
//!
//! [`DecodedControl`]: nesprotocol::v4::control::DecodedControl
//!
//! # No wall-clock timers
//!
//! Nothing here schedules anything. Subscriptions follow explicit selection and
//! catalog events, reports and probes are built only when the caller asks, and
//! every decision is a pure function of the input and the counters.

pub mod catalog;
pub mod session;
pub mod transport;

pub use catalog::WindowCatalog;
pub use session::{
    ClientError, ClientInput, ClientOutput, ClientSession, HostRefusal, InputMessage, Refusal,
    SessionOutcome, StreamState, Subscription,
};
pub use transport::{V4Client, V4Event};
