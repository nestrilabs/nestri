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
//! reads a clock. [`InputLeases::tick`] receives the host's monotonic tick
//! count, and a request is granted once [`GRACE_TICKS`] ticks have elapsed
//! since it arrived. Two hosts fed the same events at the same ticks reach the
//! same table, which is what makes the state machine testable without sleeping.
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
//! # What this module does not decide
//!
//! The idle timeout is a host policy over wall-clock activity, not a table
//! policy: the table never sees elapsed idle time and is not given a duration
//! to apply. The host calls [`LeaseEvent::Release`] when its own idle timer
//! fires. The table does own the grace timeout because its duration is fixed
//! by the design (three ticks) and is expressed in the ticks the host passes
//! to [`InputLeases::tick`].
//!
//! The table also does not assign request ids: Task 1's protocol says the host
//! assigns them, and [`LeaseEvent::Request`] carries the one the host chose. A
//! `ControlDecision` names only a request id, so request ids must be unique
//! across all pending requests of one table while they are pending.

// Task 4 wires the table into `V4Host`; until then its public surface is
// exercised only by this module's tests.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::BTreeMap;

use nesprotocol::v4::ids::WindowId;
use nesprotocol::v4::input::{KeyAction, KeyInput, PointerInput, PointerKind};

/// One connected v4 client, as the host's client table names it.
///
/// The lease table is keyed by these rather than by `ClientId` so it can be
/// tested without a `ClientTable`, and so a future transport that names
/// connections differently only has to supply a `u64`.
pub type ConnectionId = u64;

/// How many ticks an uncontested request waits before it is granted.
///
/// Three ticks is the design's short grace period: enough for a second viewer
/// to ask and be seen, short enough that a first request does not feel lost.
pub const GRACE_TICKS: u64 = 3;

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
/// These are table-level outcomes, not wire rejection reasons: the host maps
/// [`Self::NotController`] to `INPUT_REJECT_NOT_CONTROLLER` and decides what a
/// declined handoff means for the requester (the wire has no "declined"
/// message).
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
    /// The operation was refused; the host may answer the sender.
    Rejected(RejectReason),
    /// A lease ended; the host should send `ControlReleased` and stop routing
    /// that connection's input for the window.
    Released {
        /// The window whose lease ended.
        window: WindowId,
        /// The former controller.
        connection: ConnectionId,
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

/// One window's controller and its one waiting request.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct WindowState {
    controller: Option<Controller>,
    pending: Option<Pending>,
}

/// A pending request plus the tick it was recorded at.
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
/// docs for the tick contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputLeases {
    /// The last tick the host supplied. Requests are timestamped with it.
    now: u64,
    /// The last lease number the table issued or accepted.
    next_lease: u64,
    /// One entry per window that has had a request or a grant.
    windows: BTreeMap<WindowId, WindowState>,
    /// One entry per connection holding at least one key or button.
    held: BTreeMap<ConnectionId, HeldInput>,
}

impl Default for InputLeases {
    fn default() -> Self {
        Self::new()
    }
}

impl InputLeases {
    /// An empty table at tick zero with lease numbers starting at one.
    pub fn new() -> Self {
        Self {
            now: 0,
            next_lease: 0,
            windows: BTreeMap::new(),
            held: BTreeMap::new(),
        }
    }

    /// The last tick the table has seen.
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

    /// Advance the table's tick and grant any request whose grace has elapsed.
    ///
    /// A backwards tick is clamped to the last tick seen: the host's counter is
    /// monotonic, and clamping keeps a bad call from granting early. Windows
    /// are visited in id order, so two grants due at once are returned in that
    /// order.
    pub fn tick(&mut self, now: u64) -> Vec<LeaseOutcome> {
        self.now = self.now.max(now);

        let mut due = Vec::new();
        for (&window, state) in &self.windows {
            if state.controller.is_some() {
                continue;
            }
            if let Some(pending) = state.pending
                && self.now.saturating_sub(pending.since) >= GRACE_TICKS
            {
                due.push((window, pending));
            }
        }

        let mut outcomes = Vec::with_capacity(due.len());
        for (window, pending) in due {
            let lease = self.issue_lease();
            let state = self
                .windows
                .get_mut(&window)
                .expect("a due window is still in the table");
            state.pending = None;
            state.controller = Some(Controller {
                connection: pending.connection,
                lease,
            });
            outcomes.push(LeaseOutcome::Granted {
                window,
                connection: pending.connection,
                lease,
            });
        }
        outcomes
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
        let state = self.windows.entry(window).or_default();

        if let Some(controller) = state.controller
            && controller.connection == connection
        {
            // Already what the request asks for; no relay and no Busy.
            return vec![LeaseOutcome::None];
        }

        if state.pending.is_some() {
            // One request at a time: the first one must be decided before a
            // second can be relayed, whatever the controller is doing.
            return vec![LeaseOutcome::Rejected(RejectReason::Busy)];
        }

        let pending = Pending {
            connection,
            request_id,
            since: self.now,
        };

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
            return vec![LeaseOutcome::Rejected(RejectReason::NotController)];
        };

        if controller.connection != connection {
            return vec![LeaseOutcome::Rejected(RejectReason::NotController)];
        }

        if !accept {
            let state = self.windows.get_mut(&window).expect("window was just read");
            state.pending = None;
            // A decline is a valid no-op for the table: the requester stays a
            // viewer. The host may tell it, but the wire has no decline message.
            return vec![LeaseOutcome::None];
        }

        let state = self.windows.get_mut(&window).expect("window was just read");
        let previous = state.controller.take();
        state.pending = None;

        let mut outcomes = Vec::new();
        if let Some(previous) = previous {
            outcomes.push(LeaseOutcome::Released {
                window,
                connection: previous.connection,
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
        outcomes.push(LeaseOutcome::Granted {
            window,
            connection: pending.connection,
            lease,
        });
        outcomes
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

        let previous = {
            let state = self.windows.entry(window).or_default();
            if let Some(controller) = state.controller
                && lease <= controller.lease
            {
                return vec![LeaseOutcome::Rejected(RejectReason::StaleLease)];
            }
            let previous = state.controller;
            state.controller = Some(Controller { connection, lease });
            state.pending = None;
            previous
        };

        self.next_lease = self.next_lease.max(lease);

        let mut outcomes = Vec::new();
        if let Some(previous) = previous
            && previous.connection != connection
        {
            outcomes.push(LeaseOutcome::Released {
                window,
                connection: previous.connection,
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

        let mut outcomes = vec![LeaseOutcome::Released { window, connection }];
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
            outcomes.push(LeaseOutcome::Released { window, connection });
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

/// The release a held key needs: same identity and modifiers, an up action.
fn key_up(key: &KeyInput) -> InputMessage {
    InputMessage::Key(KeyInput {
        action: KeyAction::Up,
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
            vec![LeaseOutcome::Rejected(RejectReason::Busy)]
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
            vec![LeaseOutcome::Rejected(RejectReason::Busy)]
        );

        // A controlled window does not grant on grace: only the controller can
        // hand it over.
        assert!(leases.tick(100).is_empty());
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
            vec![LeaseOutcome::None]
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
        leases.remember_input(
            A,
            W,
            InputMessage::Pointer(pointer_at(W, 1, PointerKind::ButtonDown, 250_000, 500_000)),
        );
        assert_eq!(
            leases.held(A).collect::<Vec<_>>(),
            vec![key_up(W, 0x61), button_up(W, 1, 250_000, 500_000),]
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
            vec![
                LeaseOutcome::Released {
                    window: W,
                    connection: A,
                },
                LeaseOutcome::Input {
                    connection: A,
                    input: key_up(W, 0x61),
                },
                LeaseOutcome::Input {
                    connection: A,
                    input: button_up(W, 1, 250_000, 500_000),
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
            vec![LeaseOutcome::Rejected(RejectReason::NotController)]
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

        // A repeat replaces the down event and keeps the key held, with the
        // latest modifier mask.
        leases.remember_input(A, W, InputMessage::Key(key(W, 0x61, KeyAction::Repeat)));
        assert_eq!(
            leases.held(A).collect::<Vec<_>>(),
            vec![InputMessage::Key(KeyInput {
                action: KeyAction::Up,
                modifiers: INPUT_MODIFIER_CTRL,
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
                modifiers: INPUT_MODIFIER_CTRL | INPUT_MODIFIER_SHIFT,
                text: None,
                ..key(W, 0x61, KeyAction::Down)
            })]
        );
    }
}
