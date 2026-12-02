//! The controllers this client has, sent to the host.
//!
//! One thread owns them. gilrs is not `Send` on every platform, and a thread
//! of its own can block on controller events rather than being polled by a
//! window loop that may not be running at all while the window is occluded.
//!
//! What goes out is described in `nesprotocol::gamepad`: a controller's real
//! identity when it appears, and its whole state whenever that changes. What a
//! game on the far end sees is decided there, not here -- this side reports,
//! and never picks a controller family for the host.
//!
//! Controllers come from two places. gilrs finds the ones the desktop
//! platforms expose, on every desktop platform, so no desktop client needs
//! device plumbing of its own. Where gilrs cannot see them -- Android and the
//! TV platforms hand controller input to the app's own UI layer -- the app
//! reports them itself with [`Gamepads::inject`], and from there on they are
//! treated exactly like the others.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gilrs::ff::{BaseEffect, BaseEffectType, EffectBuilder, Repeat, Replay, Ticks};
use gilrs::{Axis, Button, Gamepad, GamepadId, Gilrs, GilrsBuilder};
use nesprotocol::gamepad::{PadFeedback, PadIdentity, PadMessage, PadState, button};
use tokio::sync::mpsc;

/// Slots a client may use. The same ceiling the host enforces across every
/// client; well past what any game expects, and there so a misbehaving device
/// cannot fill the box.
const MAX_SLOTS: u8 = 16;

/// How long the thread waits on a controller before checking everything else:
/// whether the gate moved, and whether the host sent rumble. Bounds how late
/// either can be noticed.
const WAKE: Duration = Duration::from_millis(4);

/// A controller reported by the app rather than found by gilrs.
///
/// The slot is the app's to choose and stays the controller's for as long as
/// it is connected. A state for a slot that was never connected announces one
/// under a generic name, so a press that beats its connect is not lost.
#[derive(Debug, Clone)]
pub enum InjectedEvent {
    Connect {
        slot: u8,
        identity: PadIdentity,
    },
    /// The whole state at once.
    State {
        slot: u8,
        state: PadState,
    },
    /// Just the buttons, for platforms that report them apart from the axes.
    Buttons {
        slot: u8,
        buttons: u32,
    },
    /// Just the sticks and triggers.
    Axes {
        slot: u8,
        left_x: i16,
        left_y: i16,
        right_x: i16,
        right_y: i16,
        left_trigger: u16,
        right_trigger: u16,
    },
    Disconnect {
        slot: u8,
    },
}

/// The motors the host wants running on one controller, for an app that
/// drives them itself: `strong` and `weak` magnitudes, for `duration_ms`
/// (zero meaning until told otherwise). Both zero means stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rumble {
    pub slot: u8,
    pub strong: u16,
    pub weak: u16,
    pub duration_ms: u16,
}

/// Where rumble goes besides gilrs: called on the controller thread, for
/// every rumble the host sends while the gate is open.
pub type RumbleSink = Box<dyn FnMut(Rumble) + Send>;

/// Runs the controller thread.
pub struct Gamepads {
    /// Whether controller state should reach the game right now.
    gate: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    injected: std::sync::mpsc::Sender<InjectedEvent>,
    /// Since when the Home button has been held, on whichever controller has
    /// held it longest; `None` while nobody holds it. See [`Gamepads::home_held`].
    home: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Gamepads {
    /// Start watching controllers.
    ///
    /// `out` and `feedback` are the session's
    /// [`gamepad_sender`](crate::ReceiveHandle::gamepad_sender) and
    /// [`gamepad_feedback`](crate::ReceiveHandle::gamepad_feedback).
    /// `rumble` is for an app that has motors gilrs cannot reach.
    ///
    /// `None` only when the thread could not be started. A platform where
    /// gilrs cannot open is logged and goes on with injected controllers
    /// alone; keyboard and mouse are not affected either way.
    pub fn spawn(
        out: mpsc::Sender<Vec<u8>>,
        feedback: std::sync::mpsc::Receiver<Vec<u8>>,
        rumble: Option<RumbleSink>,
    ) -> Option<Self> {
        let gate = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (injected, injected_rx) = std::sync::mpsc::channel();
        // Built here rather than on the thread so a failure is reported where
        // the caller can see it, not in a thread that quietly exits.
        let gilrs = match GilrsBuilder::new()
            // No deadzone and no smoothing on this side: those are the game's
            // to apply, and applying them twice changes how a stick feels.
            .with_default_filters(false)
            .build()
        {
            Ok(gilrs) => Some(gilrs),
            Err(gilrs::Error::NotImplemented(_)) => {
                tracing::info!(
                    "this platform has no controller API here; only controllers the app \
                     reports will reach the host"
                );
                None
            }
            Err(e) => {
                tracing::warn!("controllers unavailable: {e}");
                None
            }
        };
        let home = Arc::new(std::sync::Mutex::new(None));
        let thread = {
            let gate = gate.clone();
            let stop = stop.clone();
            let home = home.clone();
            std::thread::Builder::new()
                .name("gamepads".into())
                .spawn(move || {
                    Pads::new(gilrs, out, feedback, injected_rx, rumble).run(&gate, &stop, &home)
                })
                .ok()?
        };
        Some(Self {
            gate,
            stop,
            injected,
            home,
            thread: Some(thread),
        })
    }

    /// Open or close the gate. Closing it zeroes every controller the host
    /// holds and stops rumble here, so nothing is left held or shaking.
    pub fn set_gate(&self, open: bool) {
        self.gate.store(open, Ordering::Relaxed);
    }

    /// How long the Home (PS, Guide) button has been held, on the controller
    /// that has held it longest, or `None` while no controller holds it.
    ///
    /// For an app that gives a long hold a meaning of its own -- leaving a
    /// session, say -- while a press still reaches the game as usual: the
    /// button is sent to the host either way, and only the app decides what a
    /// hold is.
    pub fn home_held(&self) -> Option<Duration> {
        self.home.lock().unwrap().map(|since| since.elapsed())
    }

    /// Report a controller event the app saw itself.
    pub fn inject(&self, event: InjectedEvent) {
        let _ = self.injected.send(event);
    }
}

impl Drop for Gamepads {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A controller gilrs found.
struct Slot {
    number: u8,
    /// What the host was last told, so only a change is sent. `None` until
    /// the first state after the controller was announced.
    sent: Option<PadState>,
    rumble: Option<gilrs::ff::Effect>,
}

/// A controller the app reported. gilrs keeps the state of its own; this
/// keeps the state of these.
struct Injected {
    identity: PadIdentity,
    state: PadState,
    /// As [`Slot::sent`].
    sent: Option<PadState>,
}

impl Injected {
    fn new(identity: PadIdentity) -> Self {
        Self {
            identity,
            state: PadState::default(),
            sent: None,
        }
    }
}

struct Pads {
    gilrs: Option<Gilrs>,
    out: mpsc::Sender<Vec<u8>>,
    feedback: std::sync::mpsc::Receiver<Vec<u8>>,
    injected_rx: std::sync::mpsc::Receiver<InjectedEvent>,
    rumble_sink: Option<RumbleSink>,
    slots: HashMap<GamepadId, Slot>,
    injected: HashMap<u8, Injected>,
    gate_was_open: bool,
    /// Since when each controller holding Home has held it, by slot.
    home_since: HashMap<u8, std::time::Instant>,
}

impl Pads {
    fn new(
        gilrs: Option<Gilrs>,
        out: mpsc::Sender<Vec<u8>>,
        feedback: std::sync::mpsc::Receiver<Vec<u8>>,
        injected_rx: std::sync::mpsc::Receiver<InjectedEvent>,
        rumble_sink: Option<RumbleSink>,
    ) -> Self {
        Self {
            gilrs,
            out,
            feedback,
            injected_rx,
            rumble_sink,
            slots: HashMap::new(),
            injected: HashMap::new(),
            gate_was_open: false,
            home_since: HashMap::new(),
        }
    }

    fn run(
        mut self,
        gate: &AtomicBool,
        stop: &AtomicBool,
        home: &std::sync::Mutex<Option<std::time::Instant>>,
    ) {
        // Controllers plugged in before the session started get no connect
        // event, so they are announced here.
        let present: Vec<GamepadId> = self
            .gilrs
            .iter()
            .flat_map(|g| g.gamepads().map(|(id, _)| id))
            .collect();
        for id in present {
            self.plug(id);
        }
        while !stop.load(Ordering::Relaxed) {
            self.wait();
            while let Ok(event) = self.injected_rx.try_recv() {
                self.inject(event);
            }
            while let Ok(message) = self.feedback.try_recv() {
                self.feedback(&message);
            }
            let open = gate.load(Ordering::Relaxed);
            if open != self.gate_was_open {
                self.gate_was_open = open;
                if !open {
                    self.release();
                }
            }
            if open {
                self.publish();
            }
            self.track_home(home);
        }
        self.release();
    }

    /// Note which controllers hold Home now, and publish since when the
    /// longest of them has.
    fn track_home(&mut self, home: &std::sync::Mutex<Option<std::time::Instant>>) {
        let now = std::time::Instant::now();
        let mut holding: Vec<u8> = Vec::new();
        if let Some(gilrs) = self.gilrs.as_ref() {
            holding.extend(
                self.slots
                    .iter()
                    .filter(|(id, _)| read_state(&gilrs.gamepad(**id)).buttons & button::MODE != 0)
                    .map(|(_, slot)| slot.number),
            );
        }
        holding.extend(
            self.injected
                .iter()
                .filter(|(_, pad)| pad.state.buttons & button::MODE != 0)
                .map(|(slot, _)| *slot),
        );
        self.home_since.retain(|slot, _| holding.contains(slot));
        for slot in holding {
            self.home_since.entry(slot).or_insert(now);
        }
        *home.lock().unwrap() = self.home_since.values().min().copied();
    }

    /// Block until something happens or [`WAKE`] passes, on whichever source
    /// can block: gilrs when it is open, the app's own events otherwise.
    fn wait(&mut self) {
        let Some(gilrs) = self.gilrs.as_mut() else {
            if let Ok(event) = self.injected_rx.recv_timeout(WAKE) {
                self.inject(event);
            }
            return;
        };
        if let Some(event) = gilrs.next_event_blocking(Some(WAKE)) {
            let mut events = vec![event];
            while let Some(event) = gilrs.next_event() {
                events.push(event);
            }
            for event in events {
                self.event(event.id, event.event);
            }
        }
    }

    fn event(&mut self, id: GamepadId, event: gilrs::EventType) {
        match event {
            gilrs::EventType::Connected => self.plug(id),
            gilrs::EventType::Disconnected => self.unplug(id),
            // Every other event is read from the state gilrs keeps, in
            // `publish`, so none of them needs handling one by one.
            _ => {}
        }
    }

    /// Whether a slot number is free, among both kinds of controller.
    fn free(&self, number: u8) -> bool {
        self.slots.values().all(|s| s.number != number) && !self.injected.contains_key(&number)
    }

    fn plug(&mut self, id: GamepadId) {
        let Some(gilrs) = self.gilrs.as_ref() else {
            return;
        };
        if self.slots.contains_key(&id) {
            return;
        }
        let Some(number) = (0..MAX_SLOTS).find(|n| self.free(*n)) else {
            tracing::warn!("{MAX_SLOTS} controllers are already in use; ignoring another");
            return;
        };
        let gamepad = gilrs.gamepad(id);
        let identity = identity(&gamepad);
        tracing::info!(
            slot = number,
            name = identity.name,
            mapping = gamepad.map_name().unwrap_or("none"),
            "controller {:04x}:{:04x} connected",
            identity.vendor,
            identity.product,
        );
        self.slots.insert(
            id,
            Slot {
                number,
                sent: None,
                rumble: None,
            },
        );
        self.send(PadMessage::Connect {
            slot: number,
            identity,
        });
    }

    fn unplug(&mut self, id: GamepadId) {
        if let Some(slot) = self.slots.remove(&id) {
            tracing::info!(slot = slot.number, "controller disconnected");
            self.send(PadMessage::Disconnect { slot: slot.number });
        }
    }

    fn inject(&mut self, event: InjectedEvent) {
        match event {
            InjectedEvent::Connect { slot, identity } => {
                // The app may report a controller it already reported, as an
                // Android activity does when it is recreated. Announcing it
                // again would make the host rebuild an identical device and
                // drop what it is holding.
                if self.injected.get(&slot).map(|i| &i.identity) == Some(&identity) {
                    return;
                }
                if !self.injected.contains_key(&slot) && !self.free(slot) {
                    tracing::warn!(
                        slot,
                        "the app reported a controller on a slot already in use"
                    );
                    return;
                }
                tracing::info!(
                    slot,
                    name = identity.name,
                    "controller {:04x}:{:04x} connected (reported by the app)",
                    identity.vendor,
                    identity.product,
                );
                self.injected.insert(slot, Injected::new(identity.clone()));
                self.send(PadMessage::Connect { slot, identity });
            }
            InjectedEvent::State { slot, state } => {
                if let Some(pad) = self.injected_pad(slot) {
                    pad.state = state;
                }
            }
            InjectedEvent::Buttons { slot, buttons } => {
                if let Some(pad) = self.injected_pad(slot) {
                    pad.state.buttons = buttons;
                }
            }
            InjectedEvent::Axes {
                slot,
                left_x,
                left_y,
                right_x,
                right_y,
                left_trigger,
                right_trigger,
            } => {
                if let Some(pad) = self.injected_pad(slot) {
                    pad.state = PadState {
                        buttons: pad.state.buttons,
                        left_x,
                        left_y,
                        right_x,
                        right_y,
                        left_trigger,
                        right_trigger,
                    };
                }
            }
            InjectedEvent::Disconnect { slot } => {
                if self.injected.remove(&slot).is_some() {
                    tracing::info!(slot, "controller disconnected (reported by the app)");
                    self.send(PadMessage::Disconnect { slot });
                }
            }
        }
    }

    /// The app's controller on `slot`, announced under a generic name first
    /// if this is the first the host hears of it. `None` when the slot is out
    /// of range or held by a controller gilrs found.
    fn injected_pad(&mut self, slot: u8) -> Option<&mut Injected> {
        if !self.injected.contains_key(&slot) {
            if slot >= MAX_SLOTS || !self.free(slot) {
                return None;
            }
            let identity = PadIdentity {
                vendor: 0,
                product: 0,
                name: "Gamepad".to_string(),
            };
            tracing::info!(slot, "controller input before its connect; announcing it");
            self.send(PadMessage::Connect {
                slot,
                identity: identity.clone(),
            });
            self.injected.insert(slot, Injected::new(identity));
        }
        self.injected.get_mut(&slot)
    }

    /// Send every controller whose state changed.
    fn publish(&mut self) {
        if let Some(gilrs) = self.gilrs.as_ref() {
            let changed: Vec<(GamepadId, u8, PadState)> = self
                .slots
                .iter()
                .map(|(&id, slot)| (id, slot.number, slot.sent, read_state(&gilrs.gamepad(id))))
                .filter(|&(_, _, sent, state)| sent != Some(state))
                .map(|(id, number, _, state)| (id, number, state))
                .collect();
            for (id, number, state) in changed {
                if self.send(PadMessage::State {
                    slot: number,
                    state,
                }) {
                    self.slots.get_mut(&id).unwrap().sent = Some(state);
                }
            }
        }
        let changed: Vec<(u8, PadState)> = self
            .injected
            .iter()
            .filter(|(_, pad)| pad.sent != Some(pad.state))
            .map(|(&slot, pad)| (slot, pad.state))
            .collect();
        for (slot, state) in changed {
            if self.send(PadMessage::State { slot, state }) {
                self.injected.get_mut(&slot).unwrap().sent = Some(state);
            }
        }
    }

    /// Tell the host every controller is at rest, and stop rumbling here.
    fn release(&mut self) {
        let mut rested = Vec::new();
        for slot in self.slots.values_mut() {
            // Dropping an effect stops it.
            slot.rumble = None;
            if slot.sent.is_some_and(|s| s != PadState::default()) {
                rested.push(slot.number);
            }
        }
        for (&slot, pad) in self.injected.iter_mut() {
            // Forgotten rather than kept: a button the app saw held as the
            // gate closed is not still held when it opens, and the app will
            // say so again if it is.
            pad.state = PadState::default();
            if pad.sent.is_some_and(|s| s != PadState::default()) {
                rested.push(slot);
            }
        }
        if let Some(sink) = self.rumble_sink.as_mut() {
            for slot in self.injected.keys() {
                sink(Rumble {
                    slot: *slot,
                    strong: 0,
                    weak: 0,
                    duration_ms: 0,
                });
            }
        }
        for number in rested {
            if self.send(PadMessage::State {
                slot: number,
                state: PadState::default(),
            }) {
                if let Some(slot) = self.slots.values_mut().find(|slot| slot.number == number) {
                    slot.sent = Some(PadState::default());
                }
                if let Some(pad) = self.injected.get_mut(&number) {
                    pad.sent = Some(PadState::default());
                }
            }
        }
    }

    fn feedback(&mut self, message: &[u8]) {
        match PadFeedback::decode(message) {
            Some(PadFeedback::Rumble {
                slot,
                strong,
                weak,
                duration_ms,
            }) => self.rumble(slot, strong, weak, duration_ms),
            Some(PadFeedback::Announce { slot }) => {
                let identity = if let Some((&id, _)) =
                    self.slots.iter().find(|(_, s)| s.number == slot)
                    && let Some(gilrs) = self.gilrs.as_ref()
                {
                    // Its state again too, so the new device is not left at
                    // rest while a stick is held.
                    self.slots.get_mut(&id).unwrap().sent = None;
                    identity(&gilrs.gamepad(id))
                } else if let Some(pad) = self.injected.get_mut(&slot) {
                    pad.sent = None;
                    pad.identity.clone()
                } else {
                    tracing::debug!(
                        slot,
                        "host asked about a controller this client does not have"
                    );
                    return;
                };
                tracing::debug!(slot, "host asked for a controller again");
                self.send(PadMessage::Connect { slot, identity });
            }
            None => tracing::debug!("gamepad feedback this client does not understand"),
        }
    }

    fn rumble(&mut self, number: u8, strong: u16, weak: u16, duration_ms: u16) {
        // Not while the window is not being played: a game rumbling a
        // controller in someone's hand while they are in another window is
        // exactly the stuck state the gate exists to prevent.
        if !self.gate_was_open {
            return;
        }
        if let Some(sink) = self.rumble_sink.as_mut() {
            sink(Rumble {
                slot: number,
                strong,
                weak,
                duration_ms,
            });
        }
        let Some(gilrs) = self.gilrs.as_mut() else {
            return;
        };
        let Some((&id, _)) = self.slots.iter().find(|(_, s)| s.number == number) else {
            return;
        };
        let slot = self.slots.get_mut(&id).unwrap();
        // Replacing, never adding: the host sends what the motors should be
        // doing now, and a real controller has one pair of them.
        slot.rumble = None;
        if strong == 0 && weak == 0 {
            return;
        }
        if !gilrs.gamepad(id).is_ff_supported() {
            tracing::trace!(slot = number, "rumble for a controller that cannot");
            return;
        }
        let (play_for, repeat) = match duration_ms {
            // Until told otherwise. Replayed back to back, so continuous.
            0 => (Ticks::from_ms(1_000), Repeat::Infinitely),
            ms => (
                Ticks::from_ms(u32::from(ms)),
                Repeat::For(Ticks::from_ms(u32::from(ms))),
            ),
        };
        let scheduling = Replay {
            play_for,
            ..Default::default()
        };
        let effect = EffectBuilder::new()
            .add_effect(BaseEffect {
                kind: BaseEffectType::Strong { magnitude: strong },
                scheduling,
                ..Default::default()
            })
            .add_effect(BaseEffect {
                kind: BaseEffectType::Weak { magnitude: weak },
                scheduling,
                ..Default::default()
            })
            .repeat(repeat)
            .gamepads(&[id])
            .finish(gilrs);
        match effect.and_then(|effect| effect.play().map(|()| effect)) {
            Ok(effect) => self.slots.get_mut(&id).unwrap().rumble = Some(effect),
            // Per rumble, which a game can send many times a second.
            Err(e) => tracing::debug!(slot = number, "could not rumble: {e}"),
        }
    }

    fn send(&self, message: PadMessage) -> bool {
        let mut buf = Vec::with_capacity(32);
        message.encode(&mut buf);
        // Never blocks: a connect the host misses is recovered by its request
        // to announce again, and a failed state stays dirty for the next poll.
        match self.out.try_send(buf) {
            Ok(()) => true,
            Err(e) => {
                tracing::debug!("gamepad message could not be queued: {e}");
                false
            }
        }
    }
}

/// Who a controller is, as far as this platform can say.
fn identity(gamepad: &Gamepad<'_>) -> PadIdentity {
    PadIdentity {
        vendor: gamepad.vendor_id().unwrap_or(0),
        product: gamepad.product_id().unwrap_or(0),
        // The name the device gave the system, not the mapping database's:
        // it is what a game shows for the controller.
        name: gamepad.os_name().to_owned(),
    }
}

/// A stick axis, from gilrs's `-1..=1` with up positive, to the wire's
/// full-range `i16` with *down* positive for `y`.
fn stick(value: f32) -> i16 {
    (value.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16
}

fn trigger(value: f32) -> u16 {
    (value.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16
}

/// gilrs' legacy trigger axes use the signed axis range, with rest at -1.
/// `None` means that this controller has no trigger axis; gilrs reads an
/// unmapped axis as `0.0`, which must not be mistaken for a half-pulled trigger.
fn signed_trigger_axis(value: Option<f32>) -> u16 {
    value.map_or(0, |value| trigger((value + 1.0) * 0.5))
}

fn read_state(gamepad: &Gamepad<'_>) -> PadState {
    const BUTTONS: [(Button, u32); 17] = [
        (Button::South, button::SOUTH),
        (Button::East, button::EAST),
        (Button::North, button::NORTH),
        (Button::West, button::WEST),
        (Button::LeftTrigger, button::LEFT_SHOULDER),
        (Button::RightTrigger, button::RIGHT_SHOULDER),
        (Button::LeftTrigger2, button::LEFT_TRIGGER),
        (Button::RightTrigger2, button::RIGHT_TRIGGER),
        (Button::Select, button::SELECT),
        (Button::Start, button::START),
        (Button::Mode, button::MODE),
        (Button::LeftThumb, button::LEFT_STICK),
        (Button::RightThumb, button::RIGHT_STICK),
        (Button::DPadUp, button::DPAD_UP),
        (Button::DPadDown, button::DPAD_DOWN),
        (Button::DPadLeft, button::DPAD_LEFT),
        (Button::DPadRight, button::DPAD_RIGHT),
    ];
    let mut buttons = 0;
    for (source, bit) in BUTTONS {
        if gamepad.is_pressed(source) {
            buttons |= bit;
        }
    }
    // Some mappings give the d-pad as a pair of axes instead. Up is positive
    // there, as on the sticks.
    let dpad_x = gamepad.value(Axis::DPadX);
    let dpad_y = gamepad.value(Axis::DPadY);
    if dpad_x > 0.5 {
        buttons |= button::DPAD_RIGHT;
    } else if dpad_x < -0.5 {
        buttons |= button::DPAD_LEFT;
    }
    if dpad_y > 0.5 {
        buttons |= button::DPAD_UP;
    } else if dpad_y < -0.5 {
        buttons |= button::DPAD_DOWN;
    }
    // An analog trigger is a button with a value in most mappings and an axis
    // in some. Whichever is further pulled is the trigger.
    let pulled = |b: Button, a: Axis| {
        let from_button = gamepad.button_data(b).map_or(0.0, |d| d.value());
        // gilrs normalizes every axis to -1..=1. Its legacy trigger axes
        // therefore rest at -1 and reach +1 when fully pulled, unlike the
        // button values above, which are already 0..=1.
        let from_axis = signed_trigger_axis(gamepad.axis_data(a).map(|_| gamepad.value(a)));
        trigger(from_button).max(from_axis)
    };
    PadState {
        buttons,
        left_x: stick(gamepad.value(Axis::LeftStickX)),
        left_y: stick(-gamepad.value(Axis::LeftStickY)),
        right_x: stick(gamepad.value(Axis::RightStickX)),
        right_y: stick(-gamepad.value(Axis::RightStickY)),
        left_trigger: pulled(Button::LeftTrigger2, Axis::LeftZ),
        right_trigger: pulled(Button::RightTrigger2, Axis::RightZ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ends_of_every_range_survive() {
        assert_eq!(stick(1.0), i16::MAX);
        assert_eq!(stick(-1.0), -i16::MAX);
        assert_eq!(stick(0.0), 0);
        assert_eq!(stick(7.0), i16::MAX);
        assert_eq!(trigger(1.0), u16::MAX);
        assert_eq!(trigger(-0.3), 0);
    }

    #[test]
    fn signed_gilrs_trigger_axes_cover_the_full_trigger_range() {
        assert_eq!(signed_trigger_axis(None), 0);
        assert_eq!(signed_trigger_axis(Some(-1.0)), 0);
        assert_eq!(signed_trigger_axis(Some(0.0)), u16::MAX / 2 + 1);
        assert_eq!(signed_trigger_axis(Some(1.0)), u16::MAX);
    }
}
