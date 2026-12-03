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
//! # One route table
//!
//! A window is selected by opening it in the catalog: the core emits exactly
//! one [`Subscribe`](ClientOutput::Subscribe) carrying the negotiated profile.
//! The host answers with a `StreamAssigned`; only an assignment for a selected
//! window is accepted, and it is the only way a stream becomes routable. A
//! media datagram is then routed by the stream id in its own header to the
//! window that assignment named. Audio is one mix for the session, so an audio
//! stream has no window and is routed to [`ClientOutput::Audio`].
//!
//! # Errors and unknowns
//!
//! A control kind this build does not define is ignored: [`DecodedControl`]
//! reports it as `Unknown`, and the session leaves its state alone. A *known*
//! message whose body does not decode is an error, because the peer sent
//! something this build claims to understand and it did not. A media datagram
//! for a stream that was never assigned is counted and ignored — a datagram
//! can arrive after an unsubscribe, and one stale fragment is not a reason to
//! fail the session.
//!
//! [`DecodedControl`]: nesprotocol::v4::control::DecodedControl
//!
//! # No wall-clock timers
//!
//! Nothing here schedules anything. Subscriptions follow catalog events,
//! bitrate changes follow explicit requests, and every decision is a pure
//! function of the input.

pub mod catalog;
pub mod session;

pub use catalog::WindowCatalog;
pub use session::{
    ClientError, ClientInput, ClientOutput, ClientSession, StreamState, Subscription,
};
