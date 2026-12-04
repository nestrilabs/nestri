//! The host's per-window input lease table.
//!
//! Plan 3B's control model is one controller per host window: a connection may
//! watch every window, but its keys and pointer only reach the host window it
//! holds. This module is that state machine and nothing else — no sockets, no
//! clock, no rendering. The host feeds it [`LeaseEvent`]s from control messages
//! and its own connection lifecycle, gets [`LeaseOutcome`]s back, and turns
//! those into control replies and injected input.
//!
//! # Clock-free by construction
//!
//! A request that finds no controller is not granted immediately: the design
//! gives the current viewers a short grace period to ask too. The table never
//! reads a clock. [`InputLeases::tick`] receives the host's monotonic whole
//! seconds, and every timer is measured in those seconds: grace after
//! [`GRACE_TICKS`], an unanswered request after [`PENDING_TTL_TICKS`], and an
//! idle controller after [`InputLeases::idle_ticks`]. Two hosts fed the same
//! events at the same seconds reach the same table, which is what makes the
//! state machine testable without sleeping.
//!
//! The host calls [`InputLeases::tick`] **once per second** from its loop.
//! That call is what stamps a request's grace and pending deadlines, and what
//! releases an idle controller or expires a request even when no control
//! message arrives.
//!
//! # Deterministic outcomes
//!
//! Every map is a `BTreeMap`, so iterating controllers, pending requests or
//! held input is ordered by connection/window id rather than by hash seed.
//! Releasing a controller emits its synthetic key-up and button-up events in
//! that order, so the host injects the same release sequence on every run.
//!
//! # Held input belongs to the connection, not the window
//!
//! A disconnect releases only that connection's held keys and buttons. Another
//! controller's held key is untouched: the host tracks presses per connection
//! because one seat is shared, and a key held by A must survive B leaving.
//! [`InputLeases::held`] returns the synthetic up events for one connection;
//! the release and disconnect paths return the same events through
//! [`LeaseOutcome::Input`] after they clear the state.
//!
//! # Request ids
//!
//! The table does not assign request ids: Task 1's protocol says the host
//! assigns them, and [`LeaseEvent::Request`] carries the one the host chose. A
//! [`LeaseEvent::Decision`] names only a request id, so request ids must be
//! unique across all pending requests of one table while they are pending; a
//! duplicate is refused with [`RejectReason::Busy`].

// Task 4 wires the table into `V4Host`; until then its public surface is
// exercised only by this module's tests.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::BTreeMap;

use nesprotocol::v4::ids::WindowId;
use nesprotocol::v4::input::{
    CONTROL_REJECT_BUSY, CONTROL_REJECT_DECLINED, CONTROL_REJECT_DRAG_HELD,
    CONTROL_REJECT_NOT_CONTROLLER, CONTROL_REJECT_STALE, CONTROL_REJECT_TIMEOUT,
    CONTROL_RELEASE_DISCONNECT, CONTROL_RELEASE_RELEASED, CONTROL_RELEASE_REVOKED,
    CONTROL_RELEASE_TIMEOUT, KeyAction, KeyInput, PointerInput, PointerKind,
};

/// One connected v4 client, as the host's client table names it.
///
/// The lease table is keyed by these rather than by `ClientId` so it can be
/// tested without a `ClientTable`, and so a future transport that names
/// connections differently only has to supply a `u64`.
pub type ConnectionId = u64;

/// How many seconds an uncontested request waits before it is granted.
///
/// Three seconds is the design's short grace period: enough for a second viewer
/// to ask and be seen, short enough that a first request does not feel lost.
pub const GRACE_TICKS: u64 = 3;

/// How many seconds a request may wait for a controller's decision.
///
/// Fifteen seconds. A controller that never answers must not leave the window
/// Busy forever, so the request is answered with [`RejectReason::Timeout`] and
/// the pending slot is freed.
pub const PENDING_TTL_TICKS: u64 = 15;

/// How many seconds of no controller input may pass before the lease is
/// released.
///
/// Fifteen minutes (900 seconds). The host may change
/// [`InputLeases::idle_ticks`] to apply its own policy.
pub const DEFAULT_IDLE_TICKS: u64 = 900;

/// One input event the host may hold down.
///
/// This is the host-side pair of the two wire messages that carry input. It is
/// not a wire type: the protocol already has `KeyInput` and `PointerInput`, and
/// this enum only lets one `BTreeMap` hold both without a second table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputMessage {
    /// One keyboard event.
    Key(KeyInput),
    /// One pointer event.
    Pointer(PointerInput),
}

impl InputMessage {
    /// The window the event targets.
    pub fn window(&self) -> WindowId {
        match self {
            Self::Key(key) => key.window,
            Self::Pointer(pointer) => pointer.window,
        }
    }
}

/// One connection's current grant on one window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Controller {
    /// The connection that may input.
    pub connection: ConnectionId,
    /// The grant's lease number, monotonic per grant.
    pub lease: u64,
}

/// One request waiting for a grant or a controller's decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingRequest {
    /// The connection that asked.
    pub connection: ConnectionId,
    /// The host-assigned id a decision will echo.
    pub request_id: u64,
}

/// Why the table refused a lease operation.
///
/// [`Self::to_wire`] maps each reason to the `ControlRejected` byte the host
/// sends; the host builds that message from a [`LeaseOutcome::RequestRejected`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// One request is already pending for the window; it must be decided first.
    Busy,
    /// The connection does not hold the window's lease.
    NotController,
    /// No pending request has that id.
    UnknownRequest,
    /// The lease is not newer than the one the window already carries.
    StaleLease,
    /// The controller declined the handoff.
    Declined,
    /// The request waited [`PENDING_TTL_TICKS`] without an answer.
    Timeout,
    /// The controller still holds a pointer button, so the handoff would steal
    /// a drag.
    DragHeld,
}

impl RejectReason {
    /// The `ControlRejected` reason byte for this outcome.
    ///
    /// [`Self::UnknownRequest`] has no peer on the wire because a decision for
    /// an unknown id is host-internal; it maps to `STALE`, the closest
    /// "nothing is pending" statement if a host ever needs to send it.
    pub const fn to_wire(self) -> u16 {
        match self {
            Self::Busy => CONTROL_REJECT_BUSY,
            Self::NotController => CONTROL_REJECT_NOT_CONTROLLER,
            Self::UnknownRequest | Self::StaleLease => CONTROL_REJECT_STALE,
            Self::Declined => CONTROL_REJECT_DECLINED,
            Self::Timeout => CONTROL_REJECT_TIMEOUT,
            Self::DragHeld => CONTROL_REJECT_DRAG_HELD,
        }
    }
}

/// Why a lease ended, so the host can send the matching `ControlReleased`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseReason {
    /// The controller gave it up, or handed it to another viewer.
    Released,
    /// No controller input arrived within [`InputLeases::idle_ticks`].
    Timeout,
    /// The controller's connection went away.
    Disconnect,
    /// The host revoked the lease.
    Revoked,
}

impl ReleaseReason {
    /// The `ControlReleased` reason byte for this outcome.
    pub const fn to_wire(self) -> u16 {
        match self {
            Self::Released => CONTROL_RELEASE_RELEASED,
            Self::Timeout => CONTROL_RELEASE_TIMEOUT,
            Self::Disconnect => CONTROL_RELEASE_DISCONNECT,
            Self::Revoked => CONTROL_RELEASE_REVOKED,
        }
    }
}

/// One thing the host asked the table to do.
///
/// The host translates decoded control messages into these events and applies
/// its own connection lifecycle as [`Self::Disconnect`]. [`Self::Grant`] is the
/// host's authoritative grant (a decision, a policy override, or a test
/// fixture); the table validates its lease number and records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseEvent {
    /// A viewer asks for one window's lease.
    Request {
        /// The window the requester wants.
        window: WindowId,
        /// The viewer asking.
        connection: ConnectionId,
        /// The id the host assigned to this request.
        request_id: u64,
    },
    /// The current controller answers a relayed request.
    Decision {
        /// The controller that is answering.
        connection: ConnectionId,
        /// The request id the host relayed.
        request_id: u64,
        /// True to hand the lease over, false to keep it.
        accept: bool,
    },
    /// The host records a grant with an explicit lease number.
    Grant {
        /// The window being granted.
        window: WindowId,
        /// The connection that becomes controller.
        connection: ConnectionId,
        /// The grant's lease number. Must be newer than the window's current one.
        lease: u64,
    },
    /// The controller gives the lease up.
    Release {
        /// The window whose lease ends.
        window: WindowId,
        /// The connection giving it up.
        connection: ConnectionId,
    },
    /// A connection went away.
    Disconnect {
        /// The connection that left.
        connection: ConnectionId,
    },
}

/// One thing the host must do after an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseOutcome {
    /// A window now has a controller, and the host should send `ControlGranted`.
    Granted {
        /// The granted window.
        window: WindowId,
        /// The new controller.
        connection: ConnectionId,
        /// The new lease number.
        lease: u64,
    },
    /// A request must be relayed to the current controller.
    ///
    /// The event is the original [`LeaseEvent::Request`], so the host builds
    /// `ControlRequested { window, request_id, .. }` from the same values the
    /// requester sent. `to` names the controller that must receive it.
    Relayed {
        /// The controller to relay to.
        to: ConnectionId,
        /// The request to relay.
        event: LeaseEvent,
    },
    /// A host-internal operation was refused; there is no requester to answer.
    ///
    /// Request-triggered refusals use [`Self::RequestRejected`], which carries
    /// the window, request id and connection needed for `ControlRejected`.
    Rejected(RejectReason),
    /// A viewer's request was refused, and the host should send it
    /// `ControlRejected { window, request_id, reason }`.
    RequestRejected {
        /// The connection to answer.
        to: ConnectionId,
        /// The window the refused request was about.
        window: WindowId,
        /// The host-assigned id the request carries.
        request_id: u64,
        /// Why it was refused.
        reason: RejectReason,
    },
    /// A lease ended; the host should send `ControlReleased` with `reason` and
    /// stop routing that connection's input for the window.
    Released {
        /// The window whose lease ended.
        window: WindowId,
        /// The former controller.
        connection: ConnectionId,
        /// Why it ended.
        reason: ReleaseReason,
    },
    /// One synthetic release for input the table was holding.
    ///
    /// The host applies these to the seat without a lease check: the table has
    /// already cleared the held state, and the event exists only so a key or
    /// button is not left down.
    Input {
        /// The connection the release belongs to.
        connection: ConnectionId,
        /// The synthetic up event.
        input: InputMessage,
    },
    /// The event changed nothing the host must send.
    None,
}

/// A held key's identity within one connection's table.
///
/// Modifiers and text are not identity: a key-down and its key-up agree on
/// window, mode, symbol and usage even if the modifier mask moved in between.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct KeySlot {
    window: WindowId,
    mode: u8,
    symbol: u32,
    usage: u16,
}

impl KeySlot {
    fn of(key: &KeyInput) -> Self {
        Self {
            window: key.window,
            mode: key.mode.to_byte(),
            symbol: key.symbol,
            usage: key.usage,
        }
    }
}

/// The keys and buttons one connection is holding down.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct HeldInput {
    /// Keyed by identity so a repeat replaces the down event and an up removes it.
    keys: BTreeMap<KeySlot, KeyInput>,
    /// Keyed by `(window, button)`; the value carries the latest position.
    buttons: BTreeMap<(WindowId, u8), PointerInput>,
}

impl HeldInput {
    fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }
}

/// One window's controller, its one waiting request, and its lease history.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct WindowState {
    controller: Option<Controller>,
    pending: Option<Pending>,
    /// The highest lease number this window has ever carried. It survives a
    /// release or disconnect, so a late grant cannot move the window backwards.
    last_lease: u64,
    /// The second of the last grant or controller input, for the idle timeout.
    last_activity: u64,
}

/// A pending request plus the second it was recorded at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pending {
    connection: ConnectionId,
    request_id: u64,
    since: u64,
}

/// The host's lease table: controllers by window, held input by connection.
///
/// Construct one per host, feed it every control event and connection exit,
/// and apply the returned outcomes. It owns no I/O and no clock; see the module
/// docs for the clock contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputLeases {
    /// The last second the host supplied. Requests are timestamped with it.
    now: u64,
    /// The last lease number the table issued or accepted, across all windows.
    next_lease: u64,
    /// How many seconds without controller input release a lease.
    ///
    /// Defaults to [`DEFAULT_IDLE_TICKS`]; the host may set its own policy.
    pub idle_ticks: u64,
    /// How many seconds a pending request may wait for a decision.
    ///
    /// Defaults to [`PENDING_TTL_TICKS`]; the host may set its own policy.
    pub pending_ttl_ticks: u64,
    /// One entry per window that has had a request or a grant.
    windows: BTreeMap<WindowId, WindowState>,
    /// One entry per connection holding at least one key or button.
    held: BTreeMap<ConnectionId, HeldInput>,
    /// Releases produced by [`Self::grant_next`], which returns only a lease.
    /// The next [`Self::tick`] returns them so no key is left down.
    deferred: Vec<LeaseOutcome>,
}

impl Default for InputLeases {
    fn default() -> Self {
        Self::new()
    }
}

impl InputLeases {
    /// An empty table at second zero with lease numbers starting at one.
    pub fn new() -> Self {
        Self {
            now: 0,
            next_lease: 0,
            idle_ticks: DEFAULT_IDLE_TICKS,
            pending_ttl_ticks: PENDING_TTL_TICKS,
            windows: BTreeMap::new(),
            held: BTreeMap::new(),
            deferred: Vec::new(),
        }
    }

    /// The last second the table has seen.
    pub fn now(&self) -> u64 {
        self.now
    }

    /// The controller of `window`, if any.
    pub fn controller(&self, window: WindowId) -> Option<Controller> {
        self.windows.get(&window).and_then(|state| state.controller)
    }

    /// The request pending on `window`, if any.
    pub fn pending(&self, window: WindowId) -> Option<PendingRequest> {
        self.windows
            .get(&window)
            .and_then(|state| state.pending)
            .map(|pending| PendingRequest {
                connection: pending.connection,
                request_id: pending.request_id,
            })
    }

    /// Whether `connection` may send input for `window`.
    ///
    /// True for exactly the window's current controller. A former controller
    /// is a viewer again the moment a handoff completes, even before it has
    /// seen the new grant.
    pub fn may_input(&self, connection: ConnectionId, window: WindowId) -> bool {
        self.controller(window)
            .is_some_and(|controller| controller.connection == connection)
    }

    /// Apply one lease event and return what the host must do, in order.
    pub fn apply(&mut self, event: LeaseEvent) -> Vec<LeaseOutcome> {
        match event {
            LeaseEvent::Request {
                window,
                connection,
                request_id,
            } => self.on_request(window, connection, request_id),
            LeaseEvent::Decision {
                connection,
                request_id,
                accept,
            } => self.on_decision(connection, request_id, accept),
            LeaseEvent::Grant {
                window,
                connection,
                lease,
            } => self.on_grant(window, connection, lease),
            LeaseEvent::Release { window, connection } => self.on_release(window, connection),
            LeaseEvent::Disconnect { connection } => self.on_disconnect(connection),
        }
    }

    /// Advance the table's clock, expire stale roles, and grant due requests.
    ///
    /// The host calls this **once per second** from its loop.
    /// `now_seconds` is monotonic whole seconds; the value recorded here is the
    /// one `apply` stamps grace and pending requests with. A backwards second
    /// is clamped to the last second seen, so a bad call cannot grant early.
    ///
    /// Each window is handled in id order, and for one window in this order:
    /// an idle controller is released (with its synthetic ups), a request on
    /// an empty window is granted after [`GRACE_TICKS`] seconds, and a request
    /// waiting on a controller is refused with [`RejectReason::Timeout`] after
    /// [`Self::pending_ttl_ticks`] seconds. Releasing an idle controller makes
    /// its waiting request the next grace candidate, so a disconnect-like
    /// timeout does not strand a viewer.
    pub fn tick(&mut self, now_seconds: u64) -> Vec<LeaseOutcome> {
        self.now = self.now.max(now_seconds);
        let now_seconds = self.now;
        let idle_ticks = self.idle_ticks;
        let pending_ttl_ticks = self.pending_ttl_ticks;

        // Releases from `grant_next` have no return path of their own; they
        // lead this call's outcomes so a key is never left down.
        let mut outcomes = std::mem::take(&mut self.deferred);
        let windows: Vec<WindowId> = self.windows.keys().copied().collect();

        for window in windows {
            // 1. An idle controller loses the lease and everything it holds.
            let idle = {
                let state = &self.windows[&window];
                state
                    .controller
                    .filter(|_| now_seconds.saturating_sub(state.last_activity) >= idle_ticks)
            };
            if let Some(controller) = idle {
                let state = self.windows.get_mut(&window).expect("window was just read");
                state.controller = None;
                if let Some(pending) = state.pending.as_mut() {
                    // The waiting viewer inherits the empty window and a fresh
                    // grace period rather than expiring with the controller.
                    pending.since = now_seconds;
                }
                outcomes.push(LeaseOutcome::Released {
                    window,
                    connection: controller.connection,
                    reason: ReleaseReason::Timeout,
                });
                for input in self.take_held_window(controller.connection, window) {
                    outcomes.push(LeaseOutcome::Input {
                        connection: controller.connection,
                        input,
                    });
                }
                continue;
            }

            // 2. No controller: the first request wins once grace has elapsed.
            let due = {
                let state = &self.windows[&window];
                if state.controller.is_none() {
                    state
                        .pending
                        .filter(|pending| now_seconds.saturating_sub(pending.since) >= GRACE_TICKS)
                } else {
                    None
                }
            };
            if let Some(pending) = due {
                let lease = self.issue_lease();
                let state = self.windows.get_mut(&window).expect("window was just read");
                state.pending = None;
                state.controller = Some(Controller {
                    connection: pending.connection,
                    lease,
                });
                state.last_lease = lease;
                state.last_activity = now_seconds;
                outcomes.push(LeaseOutcome::Granted {
                    window,
                    connection: pending.connection,
                    lease,
                });
                continue;
            }

            // 3. A controller that never answers must not hold the window Busy.
            let expired = {
                let state = &self.windows[&window];
                if state.controller.is_some() {
                    state.pending.filter(|pending| {
                        now_seconds.saturating_sub(pending.since) >= pending_ttl_ticks
                    })
                } else {
                    None
                }
            };
            if let Some(pending) = expired {
                let state = self.windows.get_mut(&window).expect("window was just read");
                state.pending = None;
                outcomes.push(LeaseOutcome::RequestRejected {
                    to: pending.connection,
                    window,
                    request_id: pending.request_id,
                    reason: RejectReason::Timeout,
                });
            }
        }
        outcomes
    }

    /// Issue and record the next lease for `window` and return its number.
    ///
    /// This is the host's policy override: it allocates a globally monotonic
    /// lease and records `connection` as controller without a request. A
    /// previous controller's release and synthetic ups cannot be returned here
    /// because the signature returns only the lease; they are queued for the
    /// next [`Self::tick`], which the host calls once per second.
    ///
    /// A window's `last_lease` high-water is raised here too, so a later
    /// [`LeaseEvent::Grant`] at or below it is refused.
    pub fn grant_next(&mut self, window: WindowId, connection: ConnectionId) -> u64 {
        let lease = self.issue_lease();
        let outcomes = self.on_grant(window, connection, lease);
        debug_assert!(
            outcomes.iter().any(
                |outcome| matches!(outcome, LeaseOutcome::Granted { lease: granted, .. } if *granted == lease)
            ),
            "a fresh lease is always newer than the window's last lease"
        );
        for outcome in outcomes {
            if !matches!(outcome, LeaseOutcome::Granted { .. }) {
                self.deferred.push(outcome);
            }
        }
        lease
    }

    /// Record one input event for `connection`, if it currently controls `window`.
    ///
    /// A key-down or repeat is held; a key-up forgets the key. A button-down is
    /// held; a button-up forgets it. Motion and scroll update the position of
    /// every button the connection holds on that window, so the synthetic
    /// button-up is released where the pointer last was rather than where the
    /// drag began.
    ///
    /// Input from a viewer is ignored: the host refuses it before this call, so
    /// remembering it would make the table later release a key the seat never
    /// received. `window` must be the event's own window; a mismatch is ignored.
    pub fn remember_input(
        &mut self,
        connection: ConnectionId,
        window: WindowId,
        input: InputMessage,
    ) {
        if input.window() != window || !self.may_input(connection, window) {
            return;
        }

        if let Some(state) = self.windows.get_mut(&window) {
            state.last_activity = self.now;
        }

        match input {
            InputMessage::Key(key) => {
                let empty = {
                    let held = self.held.entry(connection).or_default();
                    match key.action {
                        KeyAction::Down | KeyAction::Repeat => {
                            held.keys.insert(KeySlot::of(&key), key);
                        }
                        KeyAction::Up => {
                            held.keys.remove(&KeySlot::of(&key));
                        }
                    }
                    held.is_empty()
                };
                if empty {
                    self.held.remove(&connection);
                }
            }
            InputMessage::Pointer(pointer) => {
                let empty = {
                    let held = self.held.entry(connection).or_default();
                    match pointer.kind {
                        PointerKind::ButtonDown => {
                            held.buttons.insert((window, pointer.button), pointer);
                        }
                        PointerKind::ButtonUp => {
                            held.buttons.remove(&(window, pointer.button));
                        }
                        PointerKind::Motion
                        | PointerKind::ScrollVertical
                        | PointerKind::ScrollHorizontal => {
                            for ((held_window, _), button) in held.buttons.iter_mut() {
                                if *held_window == window {
                                    button.x = pointer.x;
                                    button.y = pointer.y;
                                }
                            }
                        }
                    }
                    held.is_empty()
                };
                if empty {
                    self.held.remove(&connection);
                }
            }
        }
    }

    /// Drop every key and button `connection` holds, without emitting releases.
    ///
    /// This is for a caller that has already applied the synthetic up events
    /// (or is discarding the connection's state with no seat left to release).
    /// Lease roles are not touched; use [`LeaseEvent::Disconnect`] for that.
    pub fn forget(&mut self, connection: ConnectionId) {
        self.held.remove(&connection);
    }

    /// Drop a window the host catalog no longer holds.
    ///
    /// The window id is gone, so its controller cannot keep inputting into it
    /// and a pending request can never be decided. The controller is released
    /// with [`ReleaseReason::Revoked`] and every key and button it held **on
    /// that window** becomes a synthetic up event, in the same deterministic
    /// order as a disconnect. Held input on another window, and another
    /// connection's lease, are untouched.
    ///
    /// The window's entry is removed, so a repeated close emits nothing and a
    /// later request starts from no state. Outcomes already queued by
    /// [`Self::grant_next`] for the window are dropped with it: there is no
    /// lease left for them to describe.
    pub fn forget_window(&mut self, window: WindowId) -> Vec<LeaseOutcome> {
        self.deferred
            .retain(|outcome| outcome_window(outcome) != Some(window));

        let Some(state) = self.windows.remove(&window) else {
            return Vec::new();
        };
        let Some(controller) = state.controller else {
            // A pending request, if any, is dropped with the entry: it names a
            // window that no longer exists.
            return Vec::new();
        };

        let mut outcomes = vec![LeaseOutcome::Released {
            window,
            connection: controller.connection,
            reason: ReleaseReason::Revoked,
        }];
        for input in self.take_held_window(controller.connection, window) {
            outcomes.push(LeaseOutcome::Input {
                connection: controller.connection,
                input,
            });
        }
        outcomes
    }

    /// The synthetic up events that would release everything `connection` holds.
    ///
    /// The state is not changed; the caller can use this to inspect what a
    /// release would emit. Order is deterministic: keys by window/mode/symbol/
    /// usage, then buttons by window/button.
    pub fn held(&self, connection: ConnectionId) -> impl Iterator<Item = InputMessage> + '_ {
        let keys = self
            .held
            .get(&connection)
            .into_iter()
            .flat_map(|held| held.keys.values())
            .map(key_up);
        let buttons = self
            .held
            .get(&connection)
            .into_iter()
            .flat_map(|held| held.buttons.values())
            .map(pointer_up);
        keys.chain(buttons)
    }

    fn on_request(
        &mut self,
        window: WindowId,
        connection: ConnectionId,
        request_id: u64,
    ) -> Vec<LeaseOutcome> {
        if self
            .controller(window)
            .is_some_and(|controller| controller.connection == connection)
        {
            // Already what the request asks for; no relay and no Busy.
            return vec![LeaseOutcome::None];
        }

        // A decision names only a request id, so an id already pending on any
        // window cannot be reused until that request is decided.
        let duplicate_id = self.windows.values().any(|state| {
            state
                .pending
                .is_some_and(|pending| pending.request_id == request_id)
        });
        let window_busy = self
            .windows
            .get(&window)
            .is_some_and(|state| state.pending.is_some());
        if duplicate_id || window_busy {
            // One request at a time: the first one must be decided before a
            // second can be relayed, whatever the controller is doing.
            return vec![LeaseOutcome::RequestRejected {
                to: connection,
                window,
                request_id,
                reason: RejectReason::Busy,
            }];
        }

        let pending = Pending {
            connection,
            request_id,
            since: self.now,
        };
        let state = self.windows.entry(window).or_default();

        match state.controller {
            Some(controller) => {
                state.pending = Some(pending);
                vec![LeaseOutcome::Relayed {
                    to: controller.connection,
                    event: LeaseEvent::Request {
                        window,
                        connection,
                        request_id,
                    },
                }]
            }
            None => {
                // No controller: the request waits out the grace period so a
                // second viewer can ask too. `tick` grants the first one.
                state.pending = Some(pending);
                vec![LeaseOutcome::None]
            }
        }
    }

    fn on_decision(
        &mut self,
        connection: ConnectionId,
        request_id: u64,
        accept: bool,
    ) -> Vec<LeaseOutcome> {
        let found = self.windows.iter().find_map(|(&window, state)| {
            state
                .pending
                .filter(|pending| pending.request_id == request_id)
                .map(|pending| (window, pending))
        });

        let Some((window, pending)) = found else {
            return vec![LeaseOutcome::Rejected(RejectReason::UnknownRequest)];
        };

        let Some(controller) = self.controller(window) else {
            // A pending request exists only for a controlled window, except
            // during the no-controller grace period, which no controller can
            // decide. Either way there is nobody entitled to decide.
            return vec![LeaseOutcome::RequestRejected {
                to: connection,
                window,
                request_id,
                reason: RejectReason::NotController,
            }];
        };

        if controller.connection != connection {
            return vec![LeaseOutcome::RequestRejected {
                to: connection,
                window,
                request_id,
                reason: RejectReason::NotController,
            }];
        }

        if !accept {
            let state = self.windows.get_mut(&window).expect("window was just read");
            state.pending = None;
            // The requester stays a viewer, and is told why: silence would
            // look like a lost request.
            return vec![LeaseOutcome::RequestRejected {
                to: pending.connection,
                window,
                request_id,
                reason: RejectReason::Declined,
            }];
        }

        if self.holds_button(controller.connection, window) {
            // A drag belongs to the controller until every button is up; a
            // handoff here would steal the gesture mid-motion. The request
            // stays pending for a decision after the drag ends.
            return vec![LeaseOutcome::RequestRejected {
                to: connection,
                window,
                request_id,
                reason: RejectReason::DragHeld,
            }];
        }

        let state = self.windows.get_mut(&window).expect("window was just read");
        let previous = state.controller.take();
        state.pending = None;

        let mut outcomes = Vec::new();
        if let Some(previous) = previous {
            outcomes.push(LeaseOutcome::Released {
                window,
                connection: previous.connection,
                reason: ReleaseReason::Released,
            });
            for input in self.take_held_window(previous.connection, window) {
                outcomes.push(LeaseOutcome::Input {
                    connection: previous.connection,
                    input,
                });
            }
        }

        let lease = self.issue_lease();
        let state = self
            .windows
            .get_mut(&window)
            .expect("window is in the table");
        state.controller = Some(Controller {
            connection: pending.connection,
            lease,
        });
        state.last_lease = lease;
        state.last_activity = self.now;
        outcomes.push(LeaseOutcome::Granted {
            window,
            connection: pending.connection,
            lease,
        });
        outcomes
    }

    /// Whether `connection` holds a pointer button on `window`.
    fn holds_button(&self, connection: ConnectionId, window: WindowId) -> bool {
        self.held.get(&connection).is_some_and(|held| {
            held.buttons
                .keys()
                .any(|(held_window, _)| *held_window == window)
        })
    }

    fn on_grant(
        &mut self,
        window: WindowId,
        connection: ConnectionId,
        lease: u64,
    ) -> Vec<LeaseOutcome> {
        if lease == 0 {
            // The table never issues zero; a zero grant cannot be newer than
            // the window's current lease and would be indistinguishable from
            // "no lease" on the client.
            return vec![LeaseOutcome::Rejected(RejectReason::StaleLease)];
        }

        let (previous, superseded) = {
            let state = self.windows.entry(window).or_default();
            // The high-water survives release and disconnect: a grant at or
            // below it is stale even when the window has no controller.
            if lease <= state.last_lease {
                return vec![LeaseOutcome::Rejected(RejectReason::StaleLease)];
            }
            let previous = state.controller;
            let superseded = state.pending.take();
            state.controller = Some(Controller { connection, lease });
            state.last_lease = lease;
            state.last_activity = self.now;
            (previous, superseded)
        };

        self.next_lease = self.next_lease.max(lease);

        let mut outcomes = Vec::new();
        if let Some(pending) = superseded
            && pending.connection != connection
        {
            // A policy grant preempts the queued request; its requester must
            // learn why it will not be considered, rather than waiting for a
            // decision that can no longer arrive. A grant to the requester
            // itself fulfils the request instead.
            outcomes.push(LeaseOutcome::RequestRejected {
                to: pending.connection,
                window,
                request_id: pending.request_id,
                reason: RejectReason::Busy,
            });
        }
        if let Some(previous) = previous
            && previous.connection != connection
        {
            outcomes.push(LeaseOutcome::Released {
                window,
                connection: previous.connection,
                reason: ReleaseReason::Released,
            });
            for input in self.take_held_window(previous.connection, window) {
                outcomes.push(LeaseOutcome::Input {
                    connection: previous.connection,
                    input,
                });
            }
        }
        outcomes.push(LeaseOutcome::Granted {
            window,
            connection,
            lease,
        });
        outcomes
    }

    fn on_release(&mut self, window: WindowId, connection: ConnectionId) -> Vec<LeaseOutcome> {
        let Some(state) = self.windows.get_mut(&window) else {
            return vec![LeaseOutcome::Rejected(RejectReason::NotController)];
        };
        let Some(controller) = state.controller else {
            return vec![LeaseOutcome::Rejected(RejectReason::NotController)];
        };
        if controller.connection != connection {
            return vec![LeaseOutcome::Rejected(RejectReason::NotController)];
        }

        state.controller = None;
        if let Some(pending) = state.pending.as_mut() {
            // A waiting request is now first in line for the empty window;
            // its grace starts when the lease ended, not when it first asked.
            pending.since = self.now;
        }

        let mut outcomes = vec![LeaseOutcome::Released {
            window,
            connection,
            reason: ReleaseReason::Released,
        }];
        for input in self.take_held_window(connection, window) {
            outcomes.push(LeaseOutcome::Input { connection, input });
        }
        outcomes
    }

    fn on_disconnect(&mut self, connection: ConnectionId) -> Vec<LeaseOutcome> {
        let controlled: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(_, state)| {
                state
                    .controller
                    .is_some_and(|controller| controller.connection == connection)
            })
            .map(|(&window, _)| window)
            .collect();

        let mut outcomes = Vec::new();
        for window in controlled {
            let state = self
                .windows
                .get_mut(&window)
                .expect("window was just listed");
            state.controller = None;
            if let Some(pending) = state.pending.as_mut() {
                // The waiting viewer inherits the empty window and its grace.
                pending.since = self.now;
            }
            outcomes.push(LeaseOutcome::Released {
                window,
                connection,
                reason: ReleaseReason::Disconnect,
            });
        }

        // A connection that asked on a window it did not control is gone; its
        // request must not keep the window Busy for everyone else.
        for state in self.windows.values_mut() {
            if state
                .pending
                .is_some_and(|pending| pending.connection == connection)
            {
                state.pending = None;
            }
        }

        for input in self.take_held(connection) {
            outcomes.push(LeaseOutcome::Input { connection, input });
        }

        if outcomes.is_empty() {
            vec![LeaseOutcome::None]
        } else {
            outcomes
        }
    }

    /// Issue the next lease number. Always starts at one.
    fn issue_lease(&mut self) -> u64 {
        self.next_lease += 1;
        self.next_lease
    }

    /// Remove and return the synthetic releases for one connection and window.
    fn take_held_window(
        &mut self,
        connection: ConnectionId,
        window: WindowId,
    ) -> Vec<InputMessage> {
        let Some(held) = self.held.get_mut(&connection) else {
            return Vec::new();
        };

        let mut released = Vec::new();
        let keys: Vec<KeySlot> = held
            .keys
            .keys()
            .filter(|slot| slot.window == window)
            .copied()
            .collect();
        for slot in keys {
            if let Some(key) = held.keys.remove(&slot) {
                released.push(key_up(&key));
            }
        }

        let buttons: Vec<(WindowId, u8)> = held
            .buttons
            .keys()
            .filter(|(held_window, _)| *held_window == window)
            .copied()
            .collect();
        for button in buttons {
            if let Some(pointer) = held.buttons.remove(&button) {
                released.push(pointer_up(&pointer));
            }
        }

        let empty = held.is_empty();
        if empty {
            self.held.remove(&connection);
        }
        released
    }

    /// Remove and return every synthetic release for one connection.
    fn take_held(&mut self, connection: ConnectionId) -> Vec<InputMessage> {
        let Some(held) = self.held.remove(&connection) else {
            return Vec::new();
        };
        let mut released = Vec::with_capacity(held.keys.len() + held.buttons.len());
        for key in held.keys.into_values() {
            released.push(key_up(&key));
        }
        for pointer in held.buttons.into_values() {
            released.push(pointer_up(&pointer));
        }
        released
    }
}

/// The window an outcome concerns, when it names one.
///
/// Used to drop a closed window's already-queued [`InputLeases::grant_next`]
/// outcomes. A host-internal refusal names no window, and no window is what the
/// caller of this asks about either.
fn outcome_window(outcome: &LeaseOutcome) -> Option<WindowId> {
    match outcome {
        LeaseOutcome::Granted { window, .. }
        | LeaseOutcome::RequestRejected { window, .. }
        | LeaseOutcome::Released { window, .. } => Some(*window),
        LeaseOutcome::Relayed { event, .. } => match event {
            LeaseEvent::Request { window, .. } => Some(*window),
            _ => None,
        },
        LeaseOutcome::Input { input, .. } => Some(input.window()),
        LeaseOutcome::Rejected(_) | LeaseOutcome::None => None,
    }
}

/// The release a held key needs: same identity, an up action and no modifiers.
///
/// The mask must be zero. A release does not cause the key's character, and
/// sending the press-time mask would make the host reconcile to it by pressing
/// a modifier that this release is ending.
fn key_up(key: &KeyInput) -> InputMessage {
    InputMessage::Key(KeyInput {
        action: KeyAction::Up,
        modifiers: 0,
        text: None,
        ..key.clone()
    })
}

/// The release a held button needs, at the pointer's latest position.
fn pointer_up(pointer: &PointerInput) -> InputMessage {
    InputMessage::Pointer(PointerInput {
        kind: PointerKind::ButtonUp,
        amount: 0,
        ..*pointer
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::input::{INPUT_MODIFIER_CTRL, INPUT_MODIFIER_SHIFT, InputMode};

    const W: WindowId = 7;
    const OTHER: WindowId = 8;
    const A: ConnectionId = 1;
    const B: ConnectionId = 2;
    const C: ConnectionId = 3;

    fn key(window: WindowId, symbol: u32, action: KeyAction) -> KeyInput {
        KeyInput {
            window,
            mode: InputMode::Logical,
            action,
            symbol,
            usage: 0,
            modifiers: INPUT_MODIFIER_CTRL,
            text: None,
        }
    }

    fn key_up(window: WindowId, symbol: u32) -> InputMessage {
        InputMessage::Key(KeyInput {
            action: KeyAction::Up,
            modifiers: 0,
            text: None,
            ..key(window, symbol, KeyAction::Down)
        })
    }

    fn pointer_at(window: WindowId, button: u8, kind: PointerKind, x: u32, y: u32) -> PointerInput {
        PointerInput {
            window,
            x,
            y,
            kind,
            button,
            amount: 0,
        }
    }

    fn button_up(window: WindowId, button: u8, x: u32, y: u32) -> InputMessage {
        InputMessage::Pointer(PointerInput {
            kind: PointerKind::ButtonUp,
            amount: 0,
            ..pointer_at(window, button, PointerKind::ButtonDown, x, y)
        })
    }

    /// Seed a fresh window's controller with an explicit grant.
    fn seed(leases: &mut InputLeases, window: WindowId, connection: ConnectionId, lease: u64) {
        assert_eq!(
            leases.apply(LeaseEvent::Grant {
                window,
                connection,
                lease,
            }),
            vec![LeaseOutcome::Granted {
                window,
                connection,
                lease,
            }]
        );
    }

    fn request(window: WindowId, connection: ConnectionId, request_id: u64) -> LeaseEvent {
        LeaseEvent::Request {
            window,
            connection,
            request_id,
        }
    }

    #[test]
    fn a_new_window_has_no_controller() {
        let leases = InputLeases::new();

        assert_eq!(leases.controller(W), None);
        assert_eq!(leases.pending(W), None);
        assert!(!leases.may_input(A, W));
        assert_eq!(leases.held(A).count(), 0);
        assert_eq!(leases.now(), 0);
    }

    #[test]
    fn the_first_request_wins_after_the_grace_period() {
        let mut leases = InputLeases::new();
        leases.tick(10);

        assert_eq!(leases.apply(request(W, A, 1)), vec![LeaseOutcome::None]);
        assert_eq!(
            leases.pending(W),
            Some(PendingRequest {
                connection: A,
                request_id: 1,
            })
        );

        // A second viewer cannot displace the first request while it waits.
        assert_eq!(
            leases.apply(request(W, B, 2)),
            vec![LeaseOutcome::RequestRejected {
                to: B,
                window: W,
                request_id: 2,
                reason: RejectReason::Busy,
            }]
        );
        assert_eq!(
            leases.pending(W),
            Some(PendingRequest {
                connection: A,
                request_id: 1,
            })
        );

        assert!(leases.tick(12).is_empty());
        assert!(!leases.may_input(A, W));
        assert_eq!(
            leases.tick(13),
            vec![LeaseOutcome::Granted {
                window: W,
                connection: A,
                lease: 1,
            }]
        );
        assert_eq!(
            leases.controller(W),
            Some(Controller {
                connection: A,
                lease: 1,
            })
        );
        assert_eq!(leases.pending(W), None);
        assert!(leases.may_input(A, W));
        assert!(!leases.may_input(B, W));
    }

    #[test]
    fn a_backwards_tick_does_not_bring_the_grant_forward() {
        let mut leases = InputLeases::new();
        leases.tick(20);
        assert_eq!(leases.apply(request(W, A, 1)), vec![LeaseOutcome::None]);

        assert!(leases.tick(19).is_empty());
        assert_eq!(leases.now(), 20);
        assert!(leases.tick(22).is_empty());
        assert_eq!(
            leases.tick(23),
            vec![LeaseOutcome::Granted {
                window: W,
                connection: A,
                lease: 1,
            }]
        );
    }

    #[test]
    fn a_request_while_controlled_is_relayed_and_not_granted() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);

        let relayed = request(W, B, 9);
        assert_eq!(
            leases.apply(relayed.clone()),
            vec![LeaseOutcome::Relayed {
                to: A,
                event: relayed,
            }]
        );
        assert_eq!(
            leases.pending(W),
            Some(PendingRequest {
                connection: B,
                request_id: 9,
            })
        );

        // Only one request may wait for the controller's decision.
        assert_eq!(
            leases.apply(request(W, C, 10)),
            vec![LeaseOutcome::RequestRejected {
                to: C,
                window: W,
                request_id: 10,
                reason: RejectReason::Busy,
            }]
        );

        // A controlled window does not grant on grace: only the controller can
        // hand it over.
        assert!(leases.tick(GRACE_TICKS).is_empty());
        assert_eq!(
            leases.controller(W),
            Some(Controller {
                connection: A,
                lease: 1,
            })
        );
        assert!(!leases.may_input(B, W));
        assert!(!leases.may_input(C, W));
    }

    #[test]
    fn the_controller_can_decline_and_the_requester_stays_a_viewer() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);
        assert_eq!(
            leases.apply(request(W, B, 9)),
            vec![LeaseOutcome::Relayed {
                to: A,
                event: request(W, B, 9),
            }]
        );

        assert_eq!(
            leases.apply(LeaseEvent::Decision {
                connection: A,
                request_id: 9,
                accept: false,
            }),
            vec![LeaseOutcome::RequestRejected {
                to: B,
                window: W,
                request_id: 9,
                reason: RejectReason::Declined,
            }]
        );

        assert_eq!(
            leases.controller(W),
            Some(Controller {
                connection: A,
                lease: 1,
            })
        );
        assert_eq!(leases.pending(W), None);
        assert!(!leases.may_input(B, W));

        // The declined request is gone, so B may ask again.
        let again = request(W, B, 10);
        assert_eq!(
            leases.apply(again.clone()),
            vec![LeaseOutcome::Relayed {
                to: A,
                event: again,
            }]
        );
    }

    #[test]
    fn an_accepted_handoff_releases_the_old_controllers_keys() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);

        leases.remember_input(A, W, InputMessage::Key(key(W, 0x61, KeyAction::Down)));
        assert_eq!(leases.held(A).collect::<Vec<_>>(), vec![key_up(W, 0x61)]);

        assert_eq!(
            leases.apply(request(W, B, 9)),
            vec![LeaseOutcome::Relayed {
                to: A,
                event: request(W, B, 9),
            }]
        );
        assert_eq!(
            leases.apply(LeaseEvent::Decision {
                connection: A,
                request_id: 9,
                accept: true,
            }),
            vec![
                LeaseOutcome::Released {
                    window: W,
                    connection: A,
                    reason: ReleaseReason::Released,
                },
                LeaseOutcome::Input {
                    connection: A,
                    input: key_up(W, 0x61),
                },
                LeaseOutcome::Granted {
                    window: W,
                    connection: B,
                    lease: 2,
                },
            ]
        );

        assert_eq!(
            leases.controller(W),
            Some(Controller {
                connection: B,
                lease: 2,
            })
        );
        assert!(!leases.may_input(A, W));
        assert!(leases.may_input(B, W));
        assert_eq!(leases.held(A).count(), 0);
    }

    #[test]
    fn a_disconnect_releases_only_that_connections_keys() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);
        seed(&mut leases, OTHER, B, 2);

        leases.remember_input(A, W, InputMessage::Key(key(W, 0x61, KeyAction::Down)));
        leases.remember_input(
            B,
            OTHER,
            InputMessage::Key(key(OTHER, 0x62, KeyAction::Down)),
        );

        assert_eq!(
            leases.apply(LeaseEvent::Disconnect { connection: A }),
            vec![
                LeaseOutcome::Released {
                    window: W,
                    connection: A,
                    reason: ReleaseReason::Disconnect,
                },
                LeaseOutcome::Input {
                    connection: A,
                    input: key_up(W, 0x61),
                },
            ]
        );

        assert_eq!(leases.controller(W), None);
        assert!(!leases.may_input(A, W));
        assert_eq!(leases.held(A).count(), 0);

        // B's lease and held key are untouched.
        assert!(leases.may_input(B, OTHER));
        assert_eq!(
            leases.held(B).collect::<Vec<_>>(),
            vec![key_up(OTHER, 0x62)]
        );
    }

    #[test]
    fn a_stale_lease_is_rejected() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 5);

        assert_eq!(
            leases.apply(LeaseEvent::Grant {
                window: W,
                connection: B,
                lease: 5,
            }),
            vec![LeaseOutcome::Rejected(RejectReason::StaleLease)]
        );
        assert_eq!(
            leases.apply(LeaseEvent::Grant {
                window: W,
                connection: B,
                lease: 4,
            }),
            vec![LeaseOutcome::Rejected(RejectReason::StaleLease)]
        );
        assert!(leases.may_input(A, W));
        assert!(!leases.may_input(B, W));

        assert_eq!(
            leases.apply(LeaseEvent::Grant {
                window: W,
                connection: B,
                lease: 6,
            }),
            vec![
                LeaseOutcome::Released {
                    window: W,
                    connection: A,
                    reason: ReleaseReason::Released,
                },
                LeaseOutcome::Granted {
                    window: W,
                    connection: B,
                    lease: 6,
                },
            ]
        );
        assert!(!leases.may_input(A, W));
        assert!(leases.may_input(B, W));
    }

    #[test]
    fn only_the_controller_can_decide() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);
        assert_eq!(
            leases.apply(request(W, B, 9)),
            vec![LeaseOutcome::Relayed {
                to: A,
                event: request(W, B, 9),
            }]
        );

        assert_eq!(
            leases.apply(LeaseEvent::Decision {
                connection: B,
                request_id: 9,
                accept: true,
            }),
            vec![LeaseOutcome::RequestRejected {
                to: B,
                window: W,
                request_id: 9,
                reason: RejectReason::NotController,
            }]
        );
        assert_eq!(
            leases.apply(LeaseEvent::Decision {
                connection: A,
                request_id: 99,
                accept: true,
            }),
            vec![LeaseOutcome::Rejected(RejectReason::UnknownRequest)]
        );

        // The refused decision changed nothing; the controller can still accept.
        assert_eq!(
            leases.apply(LeaseEvent::Decision {
                connection: A,
                request_id: 9,
                accept: true,
            }),
            vec![
                LeaseOutcome::Released {
                    window: W,
                    connection: A,
                    reason: ReleaseReason::Released,
                },
                LeaseOutcome::Granted {
                    window: W,
                    connection: B,
                    lease: 2,
                },
            ]
        );
    }

    #[test]
    fn a_controller_requesting_again_is_a_no_op() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);

        assert_eq!(leases.apply(request(W, A, 5)), vec![LeaseOutcome::None]);
        assert_eq!(
            leases.controller(W),
            Some(Controller {
                connection: A,
                lease: 1,
            })
        );

        // The controller's request did not fill the pending slot.
        let relayed = request(W, B, 6);
        assert_eq!(
            leases.apply(relayed.clone()),
            vec![LeaseOutcome::Relayed {
                to: A,
                event: relayed,
            }]
        );
    }

    #[test]
    fn a_release_frees_the_window_and_returns_its_held_input() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);
        leases.remember_input(A, W, InputMessage::Key(key(W, 0x61, KeyAction::Down)));
        leases.remember_input(
            A,
            W,
            InputMessage::Pointer(pointer_at(W, 1, PointerKind::ButtonDown, 10, 20)),
        );

        assert_eq!(
            leases.apply(LeaseEvent::Release {
                window: W,
                connection: A,
            }),
            vec![
                LeaseOutcome::Released {
                    window: W,
                    connection: A,
                    reason: ReleaseReason::Released,
                },
                LeaseOutcome::Input {
                    connection: A,
                    input: key_up(W, 0x61),
                },
                LeaseOutcome::Input {
                    connection: A,
                    input: button_up(W, 1, 10, 20),
                },
            ]
        );
        assert_eq!(leases.controller(W), None);
        assert!(!leases.may_input(A, W));
        assert_eq!(leases.held(A).count(), 0);

        // A second release has nothing to give up.
        assert_eq!(
            leases.apply(LeaseEvent::Release {
                window: W,
                connection: A,
            }),
            vec![LeaseOutcome::Rejected(RejectReason::NotController)]
        );

        // The empty window is available to the next request after grace.
        assert_eq!(leases.apply(request(W, B, 7)), vec![LeaseOutcome::None]);
        assert_eq!(
            leases.tick(3),
            vec![LeaseOutcome::Granted {
                window: W,
                connection: B,
                lease: 2,
            }]
        );
    }

    #[test]
    fn a_held_key_tracks_down_repeat_and_up() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);
        assert!(leases.held(A).next().is_none());

        leases.remember_input(A, W, InputMessage::Key(key(W, 0x61, KeyAction::Down)));
        assert_eq!(leases.held(A).collect::<Vec<_>>(), vec![key_up(W, 0x61)]);

        // A repeat replaces the down event and keeps the key held. Its
        // eventual synthetic release carries no modifier mask: the up event
        // must not re-press a modifier it is ending.
        leases.remember_input(A, W, InputMessage::Key(key(W, 0x61, KeyAction::Repeat)));
        assert_eq!(
            leases.held(A).collect::<Vec<_>>(),
            vec![InputMessage::Key(KeyInput {
                action: KeyAction::Up,
                modifiers: 0,
                text: None,
                ..key(W, 0x61, KeyAction::Down)
            })]
        );

        leases.remember_input(A, W, InputMessage::Key(key(W, 0x61, KeyAction::Up)));
        assert_eq!(leases.held(A).count(), 0);
    }

    #[test]
    fn a_held_button_releases_at_its_last_position() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);

        leases.remember_input(
            A,
            W,
            InputMessage::Pointer(pointer_at(W, 1, PointerKind::ButtonDown, 100, 200)),
        );
        leases.remember_input(
            A,
            W,
            InputMessage::Pointer(pointer_at(W, 1, PointerKind::Motion, 300, 400)),
        );

        assert_eq!(
            leases.held(A).collect::<Vec<_>>(),
            vec![button_up(W, 1, 300, 400)]
        );

        leases.remember_input(
            A,
            W,
            InputMessage::Pointer(pointer_at(W, 1, PointerKind::ButtonUp, 300, 400)),
        );
        assert_eq!(leases.held(A).count(), 0);
    }

    #[test]
    fn remember_input_is_ignored_for_a_viewer() {
        let mut leases = InputLeases::new();

        leases.remember_input(A, W, InputMessage::Key(key(W, 0x61, KeyAction::Down)));
        assert_eq!(leases.held(A).count(), 0);

        seed(&mut leases, W, A, 1);
        assert_eq!(leases.held(A).count(), 0);

        // A different window is not this controller's to hold input on.
        leases.remember_input(
            A,
            OTHER,
            InputMessage::Key(key(OTHER, 0x62, KeyAction::Down)),
        );
        assert_eq!(leases.held(A).count(), 0);
    }

    #[test]
    fn forgetting_a_window_releases_its_controller_and_pending_request() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);
        leases.remember_input(A, W, InputMessage::Key(key(W, 0x61, KeyAction::Down)));
        leases.remember_input(
            A,
            W,
            InputMessage::Pointer(pointer_at(W, 1, PointerKind::ButtonDown, 10, 20)),
        );
        assert_eq!(
            leases.apply(request(W, B, 9)),
            vec![LeaseOutcome::Relayed {
                to: A,
                event: request(W, B, 9),
            }]
        );

        assert_eq!(
            leases.forget_window(W),
            vec![
                LeaseOutcome::Released {
                    window: W,
                    connection: A,
                    reason: ReleaseReason::Revoked,
                },
                LeaseOutcome::Input {
                    connection: A,
                    input: key_up(W, 0x61),
                },
                LeaseOutcome::Input {
                    connection: A,
                    input: button_up(W, 1, 10, 20),
                },
            ]
        );
        assert_eq!(leases.controller(W), None);
        assert_eq!(
            leases.pending(W),
            None,
            "a closed window cannot keep a request busy"
        );
        assert_eq!(leases.held(A).count(), 0);

        // The entry is gone, so a repeated close has nothing to emit.
        assert_eq!(leases.forget_window(W), Vec::new());
    }

    #[test]
    fn forgetting_a_window_keeps_its_connections_input_on_another_window() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);
        seed(&mut leases, OTHER, A, 2);
        leases.remember_input(A, W, InputMessage::Key(key(W, 0x61, KeyAction::Down)));
        leases.remember_input(
            A,
            OTHER,
            InputMessage::Key(key(OTHER, 0x62, KeyAction::Down)),
        );

        assert_eq!(
            leases.forget_window(W),
            vec![
                LeaseOutcome::Released {
                    window: W,
                    connection: A,
                    reason: ReleaseReason::Revoked,
                },
                LeaseOutcome::Input {
                    connection: A,
                    input: key_up(W, 0x61),
                },
            ]
        );
        assert!(leases.may_input(A, OTHER));
        assert_eq!(
            leases.held(A).collect::<Vec<_>>(),
            vec![key_up(OTHER, 0x62)]
        );
    }

    #[test]
    fn forget_drops_held_input_without_ending_the_lease() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);
        leases.remember_input(A, W, InputMessage::Key(key(W, 0x61, KeyAction::Down)));
        assert_eq!(leases.held(A).count(), 1);

        leases.forget(A);

        assert_eq!(leases.held(A).count(), 0);
        assert!(leases.may_input(A, W));
        assert_eq!(
            leases.controller(W),
            Some(Controller {
                connection: A,
                lease: 1,
            })
        );
    }

    #[test]
    fn a_disconnect_drops_a_pending_request() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, B, 1);
        assert_eq!(
            leases.apply(request(W, A, 20)),
            vec![LeaseOutcome::Relayed {
                to: B,
                event: request(W, A, 20),
            }]
        );

        assert_eq!(
            leases.apply(LeaseEvent::Disconnect { connection: A }),
            vec![LeaseOutcome::None]
        );
        assert_eq!(leases.pending(W), None);

        // The departed viewer's request no longer makes the window Busy.
        let next = request(W, C, 21);
        assert_eq!(
            leases.apply(next.clone()),
            vec![LeaseOutcome::Relayed { to: B, event: next }]
        );
        assert!(leases.may_input(B, W));
    }

    #[test]
    fn a_controller_disconnect_lets_the_pending_request_win_after_grace() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);
        assert_eq!(
            leases.apply(request(W, B, 9)),
            vec![LeaseOutcome::Relayed {
                to: A,
                event: request(W, B, 9),
            }]
        );

        assert_eq!(
            leases.apply(LeaseEvent::Disconnect { connection: A }),
            vec![LeaseOutcome::Released {
                window: W,
                connection: A,
                reason: ReleaseReason::Disconnect,
            }]
        );
        assert_eq!(leases.controller(W), None);
        assert_eq!(
            leases.pending(W),
            Some(PendingRequest {
                connection: B,
                request_id: 9,
            })
        );

        assert!(leases.tick(2).is_empty());
        assert_eq!(
            leases.tick(3),
            vec![LeaseOutcome::Granted {
                window: W,
                connection: B,
                lease: 2,
            }]
        );
    }

    #[test]
    fn a_shifted_modifier_does_not_make_a_second_held_key() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);

        leases.remember_input(A, W, InputMessage::Key(key(W, 0x61, KeyAction::Down)));
        leases.remember_input(
            A,
            W,
            InputMessage::Key(KeyInput {
                modifiers: INPUT_MODIFIER_CTRL | INPUT_MODIFIER_SHIFT,
                ..key(W, 0x61, KeyAction::Repeat)
            }),
        );

        assert_eq!(leases.held(A).count(), 1);
        assert_eq!(
            leases.held(A).collect::<Vec<_>>(),
            vec![InputMessage::Key(KeyInput {
                action: KeyAction::Up,
                modifiers: 0,
                text: None,
                ..key(W, 0x61, KeyAction::Down)
            })]
        );
    }

    #[test]
    fn reasons_map_to_their_wire_codes() {
        assert_eq!(RejectReason::Busy.to_wire(), CONTROL_REJECT_BUSY);
        assert_eq!(RejectReason::Declined.to_wire(), CONTROL_REJECT_DECLINED);
        assert_eq!(
            RejectReason::NotController.to_wire(),
            CONTROL_REJECT_NOT_CONTROLLER
        );
        assert_eq!(RejectReason::StaleLease.to_wire(), CONTROL_REJECT_STALE);
        assert_eq!(RejectReason::Timeout.to_wire(), CONTROL_REJECT_TIMEOUT);
        assert_eq!(RejectReason::DragHeld.to_wire(), CONTROL_REJECT_DRAG_HELD);

        assert_eq!(ReleaseReason::Released.to_wire(), CONTROL_RELEASE_RELEASED);
        assert_eq!(ReleaseReason::Timeout.to_wire(), CONTROL_RELEASE_TIMEOUT);
        assert_eq!(
            ReleaseReason::Disconnect.to_wire(),
            CONTROL_RELEASE_DISCONNECT
        );
        assert_eq!(ReleaseReason::Revoked.to_wire(), CONTROL_RELEASE_REVOKED);
    }

    #[test]
    fn a_lease_never_regresses_after_release_or_disconnect() {
        let mut leases = InputLeases::new();
        let lease = leases.grant_next(W, A);
        assert_eq!(lease, 1);
        assert!(leases.may_input(A, W));

        assert_eq!(
            leases.apply(LeaseEvent::Release {
                window: W,
                connection: A,
            }),
            vec![LeaseOutcome::Released {
                window: W,
                connection: A,
                reason: ReleaseReason::Released,
            }]
        );
        assert_eq!(leases.controller(W), None);

        // The high-water survives the release: the old lease is still stale.
        assert_eq!(
            leases.apply(LeaseEvent::Grant {
                window: W,
                connection: B,
                lease,
            }),
            vec![LeaseOutcome::Rejected(RejectReason::StaleLease)]
        );
        assert_eq!(
            leases.apply(LeaseEvent::Grant {
                window: W,
                connection: B,
                lease: lease + 1,
            }),
            vec![LeaseOutcome::Granted {
                window: W,
                connection: B,
                lease: lease + 1,
            }]
        );

        // And it survives a disconnect too.
        assert_eq!(
            leases.apply(LeaseEvent::Disconnect { connection: B }),
            vec![LeaseOutcome::Released {
                window: W,
                connection: B,
                reason: ReleaseReason::Disconnect,
            }]
        );
        assert_eq!(
            leases.apply(LeaseEvent::Grant {
                window: W,
                connection: C,
                lease: lease + 1,
            }),
            vec![LeaseOutcome::Rejected(RejectReason::StaleLease)]
        );
        assert_eq!(
            leases.apply(LeaseEvent::Grant {
                window: W,
                connection: C,
                lease: lease + 2,
            }),
            vec![LeaseOutcome::Granted {
                window: W,
                connection: C,
                lease: lease + 2,
            }]
        );
    }

    #[test]
    fn an_idle_controller_loses_its_lease_and_held_inputs() {
        let mut leases = InputLeases::new();
        assert_eq!(leases.idle_ticks, DEFAULT_IDLE_TICKS);
        leases.tick(100);
        seed(&mut leases, W, A, 1);
        leases.remember_input(A, W, InputMessage::Key(key(W, 0x61, KeyAction::Down)));

        assert!(
            leases.tick(100 + DEFAULT_IDLE_TICKS - 1).is_empty(),
            "one second short of the idle limit keeps the lease"
        );
        assert!(leases.may_input(A, W));

        assert_eq!(
            leases.tick(100 + DEFAULT_IDLE_TICKS),
            vec![
                LeaseOutcome::Released {
                    window: W,
                    connection: A,
                    reason: ReleaseReason::Timeout,
                },
                LeaseOutcome::Input {
                    connection: A,
                    input: key_up(W, 0x61),
                },
            ]
        );
        assert_eq!(leases.controller(W), None);
        assert!(!leases.may_input(A, W));
        assert_eq!(leases.held(A).count(), 0);
    }

    #[test]
    fn an_idle_controller_releases_its_held_button() {
        let mut leases = InputLeases::new();
        leases.tick(200);
        seed(&mut leases, W, A, 1);
        leases.remember_input(
            A,
            W,
            InputMessage::Pointer(pointer_at(W, 1, PointerKind::ButtonDown, 40, 60)),
        );

        assert_eq!(
            leases.tick(200 + DEFAULT_IDLE_TICKS),
            vec![
                LeaseOutcome::Released {
                    window: W,
                    connection: A,
                    reason: ReleaseReason::Timeout,
                },
                LeaseOutcome::Input {
                    connection: A,
                    input: button_up(W, 1, 40, 60),
                },
            ]
        );
        assert!(!leases.may_input(A, W));
        assert_eq!(leases.held(A).count(), 0);
    }

    #[test]
    fn a_grant_supersedes_a_pending_request_with_busy() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);
        assert_eq!(
            leases.apply(request(W, B, 9)),
            vec![LeaseOutcome::Relayed {
                to: A,
                event: request(W, B, 9),
            }]
        );

        assert_eq!(
            leases.apply(LeaseEvent::Grant {
                window: W,
                connection: C,
                lease: 2,
            }),
            vec![
                LeaseOutcome::RequestRejected {
                    to: B,
                    window: W,
                    request_id: 9,
                    reason: RejectReason::Busy,
                },
                LeaseOutcome::Released {
                    window: W,
                    connection: A,
                    reason: ReleaseReason::Released,
                },
                LeaseOutcome::Granted {
                    window: W,
                    connection: C,
                    lease: 2,
                },
            ]
        );
        assert_eq!(leases.pending(W), None);
        assert!(leases.may_input(C, W));
    }

    #[test]
    fn grant_next_supersedes_a_pending_request_on_the_next_second() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);
        assert_eq!(
            leases.apply(request(W, B, 9)),
            vec![LeaseOutcome::Relayed {
                to: A,
                event: request(W, B, 9),
            }]
        );

        assert_eq!(leases.grant_next(W, C), 2);
        assert_eq!(
            leases.tick(0),
            vec![
                LeaseOutcome::RequestRejected {
                    to: B,
                    window: W,
                    request_id: 9,
                    reason: RejectReason::Busy,
                },
                LeaseOutcome::Released {
                    window: W,
                    connection: A,
                    reason: ReleaseReason::Released,
                },
            ],
            "grant_next cannot return outcomes, so the refusal leads the next second"
        );
        assert_eq!(leases.pending(W), None);
        assert!(leases.may_input(C, W));
    }

    #[test]
    fn an_unanswered_request_expires_and_reaches_the_requester() {
        let mut leases = InputLeases::new();
        assert_eq!(leases.pending_ttl_ticks, PENDING_TTL_TICKS);
        seed(&mut leases, W, A, 1);
        assert_eq!(
            leases.apply(request(W, B, 9)),
            vec![LeaseOutcome::Relayed {
                to: A,
                event: request(W, B, 9),
            }]
        );

        assert!(leases.tick(PENDING_TTL_TICKS - 1).is_empty());
        assert_eq!(
            leases.pending(W),
            Some(PendingRequest {
                connection: B,
                request_id: 9,
            })
        );

        assert_eq!(
            leases.tick(PENDING_TTL_TICKS),
            vec![LeaseOutcome::RequestRejected {
                to: B,
                window: W,
                request_id: 9,
                reason: RejectReason::Timeout,
            }]
        );
        assert_eq!(leases.pending(W), None);
        assert!(leases.may_input(A, W));

        // The expired request no longer makes the window Busy.
        let next = request(W, C, 10);
        assert_eq!(
            leases.apply(next.clone()),
            vec![LeaseOutcome::Relayed { to: A, event: next }]
        );
    }

    #[test]
    fn a_duplicate_request_id_is_refused() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);
        seed(&mut leases, OTHER, B, 2);

        assert_eq!(
            leases.apply(request(W, C, 9)),
            vec![LeaseOutcome::Relayed {
                to: A,
                event: request(W, C, 9),
            }]
        );

        // The same id cannot identify a second pending request on another
        // window: a decision names only the id.
        assert_eq!(
            leases.apply(request(OTHER, C, 9)),
            vec![LeaseOutcome::RequestRejected {
                to: C,
                window: OTHER,
                request_id: 9,
                reason: RejectReason::Busy,
            }]
        );
        assert_eq!(leases.pending(OTHER), None);

        // A different id on a window that already has a pending request is
        // Busy for the ordinary reason.
        assert_eq!(
            leases.apply(request(W, C, 10)),
            vec![LeaseOutcome::RequestRejected {
                to: C,
                window: W,
                request_id: 10,
                reason: RejectReason::Busy,
            }]
        );
    }

    #[test]
    fn a_handoff_is_refused_while_the_controller_holds_a_button() {
        let mut leases = InputLeases::new();
        seed(&mut leases, W, A, 1);
        leases.remember_input(
            A,
            W,
            InputMessage::Pointer(pointer_at(W, 1, PointerKind::ButtonDown, 100, 200)),
        );
        assert_eq!(
            leases.apply(request(W, B, 9)),
            vec![LeaseOutcome::Relayed {
                to: A,
                event: request(W, B, 9),
            }]
        );

        assert_eq!(
            leases.apply(LeaseEvent::Decision {
                connection: A,
                request_id: 9,
                accept: true,
            }),
            vec![LeaseOutcome::RequestRejected {
                to: A,
                window: W,
                request_id: 9,
                reason: RejectReason::DragHeld,
            }]
        );
        assert_eq!(
            leases.controller(W),
            Some(Controller {
                connection: A,
                lease: 1,
            })
        );
        assert_eq!(
            leases.pending(W),
            Some(PendingRequest {
                connection: B,
                request_id: 9,
            })
        );
        assert_eq!(
            leases.held(A).collect::<Vec<_>>(),
            vec![button_up(W, 1, 100, 200)]
        );

        // Once the drag ends, the same pending request can be accepted.
        leases.remember_input(
            A,
            W,
            InputMessage::Pointer(pointer_at(W, 1, PointerKind::ButtonUp, 100, 200)),
        );
        assert_eq!(
            leases.apply(LeaseEvent::Decision {
                connection: A,
                request_id: 9,
                accept: true,
            }),
            vec![
                LeaseOutcome::Released {
                    window: W,
                    connection: A,
                    reason: ReleaseReason::Released,
                },
                LeaseOutcome::Granted {
                    window: W,
                    connection: B,
                    lease: 2,
                },
            ]
        );
    }
}
