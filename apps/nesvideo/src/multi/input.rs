//! Client-side control state: who owns a window's input, and what one event
//! routes to.
//!
//! A presenter starts as a **viewer**. It captures nothing until the host
//! grants it the window's lease, and the grant only counts when it answers a
//! request this presenter made. The state machine here is deliberately pure:
//! winit events arrive through [`UiKeyEvent`] and plain coordinates, so every
//! rule is testable without a window, a host or a display.
//!
//! Two invariants shape the API:
//!
//! - Nothing is sent while the overlay chord is handled. `Ctrl+Shift+D` toggles
//!   the control menu locally, and neither its press nor its release may reach
//!   the game.
//! - Leaving the controller role never drops a held key or button silently.
//!   [`ControlUi::lose_control`], [`ControlUi::focus_lost`] and an accepted
//!   handoff all return the releases the caller must send before the lease is
//!   gone, using the same one control stream as everything else.

use std::collections::BTreeMap;

use nesclient::v4::InputMessage;
use nesprotocol::v4::ids::WindowId as RemoteWindowId;
use nesprotocol::v4::input::{
    CONTROL_RELEASE_RELEASED, KeyAction, KeyInput, PointerInput, PointerKind,
};
use winit::event::{ElementState, KeyEvent};
use winit::keyboard::{Key, KeyCode, ModifiersState, PhysicalKey};

use crate::input::{KeyMode, MappedKey, ModifierState, map_parts};

/// Which side of a window's control handoff this presenter is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlState {
    /// Watching only: no key or pointer event is sent.
    Viewer,
    /// A `ControlRequest` is in flight. `request_id` is this client's local
    /// correlation number (the host mints the wire id, which only the relayed
    /// request or a rejection names).
    Requesting { request_id: u64 },
    /// This presenter holds the window's lease.
    Controller { lease: u64 },
    /// This presenter is the controller and another client has asked for the
    /// lease. It still drives the window until it answers.
    PendingRequest { request_id: u64 },
}

/// The control menu's state is the presenter's control state.
///
/// Named separately for the overlay it describes; there is one such state per
/// presenter and no second copy for the UI to disagree with.
pub type ControlOverlay = ControlState;

/// What one input event asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputRoute {
    /// Nothing to send: a viewer's event, an unmapped key, or the overlay
    /// chord.
    Dropped,
    /// `Ctrl+Shift+D` toggled the control menu. No input was sent.
    Toggled,
    /// Send exactly this on the session's control stream.
    Send(InputMessage),
}

/// One key event reduced to what mapping needs, so no display is required.
///
/// [`Self::from_winit`] is the only adapter; everything else is pure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiKeyEvent {
    pub logical: Option<Key>,
    pub physical: Option<PhysicalKey>,
    pub text: Option<String>,
    pub action: KeyAction,
}

impl UiKeyEvent {
    /// Reduce a winit key event to the fields the mapper reads.
    pub fn from_winit(event: &KeyEvent) -> Self {
        let action = match (event.state, event.repeat) {
            (ElementState::Released, _) => KeyAction::Up,
            (_, true) => KeyAction::Repeat,
            _ => KeyAction::Down,
        };
        Self {
            logical: Some(event.logical_key.clone()),
            physical: Some(event.physical_key),
            text: event.text.as_ref().map(|text| text.to_string()),
            action,
        }
    }

    fn is_press(&self) -> bool {
        self.action == KeyAction::Down
    }

    fn is_release(&self) -> bool {
        self.action == KeyAction::Up
    }
}

/// A key this presenter has sent as down and not yet released.
#[derive(Debug, Clone)]
struct HeldKey {
    /// What identifies the physical key across a release, so a helpfully
    /// different logical key on the up event still releases the same key.
    identity: KeyIdentity,
    key: MappedKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum KeyIdentity {
    Physical(PhysicalKey),
    Fields { symbol: u32, usage: u16 },
}

impl KeyIdentity {
    fn of(physical: Option<PhysicalKey>, key: &MappedKey) -> Self {
        match physical {
            Some(physical) => Self::Physical(physical),
            None => Self::Fields {
                symbol: key.symbol,
                usage: key.usage,
            },
        }
    }
}

/// One presenter's control state: the lease, held input and the local menu.
#[derive(Debug)]
pub struct ControlUi {
    window: RemoteWindowId,
    mode: KeyMode,
    state: ControlState,
    /// The lease this presenter holds, independent of `state`: a controller
    /// with a relayed request pending is still the controller.
    lease: Option<u64>,
    overlay: bool,
    cursors_hidden: bool,
    /// The next local correlation id for a request this presenter makes.
    next_request_id: u64,
    modifiers: ModifierState,
    held_modifiers: ModifiersState,
    held_keys: Vec<HeldKey>,
    /// Held buttons with the last pointer position they were sent at.
    held_buttons: BTreeMap<u8, (u32, u32)>,
    pointer: (u32, u32),
    /// True between the chord's press and its release, so the release is not
    /// forwarded as an ordinary `D` up event.
    chord_held: bool,
}

impl ControlUi {
    /// A presenter starts as a viewer with its menu closed.
    pub fn new(window: RemoteWindowId) -> Self {
        Self {
            window,
            mode: KeyMode::Logical,
            state: ControlState::Viewer,
            lease: None,
            overlay: false,
            cursors_hidden: false,
            next_request_id: 1,
            modifiers: ModifierState::default(),
            held_modifiers: ModifiersState::empty(),
            held_keys: Vec::new(),
            held_buttons: BTreeMap::new(),
            pointer: (0, 0),
            chord_held: false,
        }
    }

    pub fn window(&self) -> RemoteWindowId {
        self.window
    }

    pub fn mode(&self) -> KeyMode {
        self.mode
    }

    /// The mapping mode applies from the next mapped event; held keys are
    /// released in the mode they were pressed in.
    pub fn set_mode(&mut self, mode: KeyMode) {
        self.mode = mode;
    }

    pub fn state(&self) -> ControlState {
        self.state
    }

    /// Whether this presenter currently drives the window. A controller with a
    /// pending handoff request still does.
    pub fn is_controller(&self) -> bool {
        self.lease.is_some()
            && matches!(
                self.state,
                ControlState::Controller { .. } | ControlState::PendingRequest { .. }
            )
    }

    pub fn lease(&self) -> Option<u64> {
        self.lease
    }

    pub fn overlay_open(&self) -> bool {
        self.overlay
    }

    /// The menu as the text [`crate::debug_overlay::DebugOverlay::control`]
    /// draws, one command per line.
    pub fn control_menu_text(&self) -> String {
        self.overlay_lines().join("\n")
    }

    pub fn toggle_overlay(&mut self) {
        self.overlay = !self.overlay;
    }

    pub fn cursors_hidden(&self) -> bool {
        self.cursors_hidden
    }

    pub fn toggle_remote_cursors(&mut self) {
        self.cursors_hidden = !self.cursors_hidden;
    }

    /// Ask for control. Returns the request's local correlation id when this
    /// presenter was a plain viewer; any other state is already asking or
    /// already driving, so nothing is sent.
    pub fn request_control(&mut self) -> Option<u64> {
        if self.state != ControlState::Viewer {
            return None;
        }
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1);
        self.state = ControlState::Requesting { request_id };
        Some(request_id)
    }

    /// Accept a grant that answers this presenter's own request.
    ///
    /// Returns `false` for a grant that arrives while no request is in flight:
    /// a broadcast grant for another client's request is not this presenter's
    /// lease, and applying it would let every viewer capture input.
    pub fn granted(&mut self, lease: u64) -> bool {
        if !matches!(self.state, ControlState::Requesting { .. }) {
            return false;
        }
        self.state = ControlState::Controller { lease };
        self.lease = Some(lease);
        true
    }

    /// Note the host's relayed request. Only the controller can receive one.
    pub fn pending_request(&mut self, request_id: u64) -> bool {
        if !self.is_controller() {
            return false;
        }
        self.state = ControlState::PendingRequest { request_id };
        true
    }

    /// Give the lease up (or cancel a request). Returns every held input's
    /// release, which the caller must send before the lease is gone.
    pub fn release_control(&mut self) -> Vec<InputMessage> {
        self.leave()
    }

    /// The host ended the lease. Same releases as a release, without the
    /// caller sending a `ControlReleased` of its own.
    pub fn lose_control(&mut self) -> Vec<InputMessage> {
        self.leave()
    }

    /// The window lost focus. Releases everything held and returns to viewer,
    /// so the next event is not sent with modifiers the host never saw.
    pub fn focus_lost(&mut self) -> Vec<InputMessage> {
        self.overlay = false;
        self.leave()
    }

    fn leave(&mut self) -> Vec<InputMessage> {
        let releases = self.release_held();
        self.state = ControlState::Viewer;
        self.lease = None;
        self.modifiers.reset();
        self.held_modifiers = ModifiersState::empty();
        self.chord_held = false;
        releases
    }

    /// Answer a relayed request. Accepting hands the window away, so the held
    /// input is released first; declining keeps the lease.
    ///
    /// Returns the request id to echo in `ControlDecision` (if there was one),
    /// whether the lease moves, and the releases to send first.
    pub fn resolve_request(&mut self, accept: bool) -> RequestDecision {
        let ControlState::PendingRequest { request_id } = self.state else {
            return RequestDecision::none();
        };
        if accept {
            let releases = self.leave();
            RequestDecision {
                request_id: Some(request_id),
                accepted: true,
                releases,
            }
        } else {
            let lease = self.lease.unwrap_or_default();
            self.state = ControlState::Controller { lease };
            RequestDecision {
                request_id: Some(request_id),
                accepted: false,
                releases: Vec::new(),
            }
        }
    }

    /// The menu's lines, for [`crate::debug_overlay::DebugOverlay`]. Text only:
    /// the command that each line stands for is the method above.
    pub fn overlay_lines(&self) -> Vec<&'static str> {
        let mut lines = Vec::new();
        match self.state {
            ControlState::Viewer => lines.push("Request control"),
            ControlState::Requesting { .. } => lines.push("Requesting control..."),
            ControlState::Controller { .. } => lines.push("Release control"),
            ControlState::PendingRequest { .. } => {
                lines.push("Grant control");
                lines.push("Decline request");
                lines.push("Release control");
            }
        }
        lines.push(if self.cursors_hidden {
            "Show remote cursors"
        } else {
            "Hide remote cursors"
        });
        lines
    }

    /// Feed a moved-modifiers event.
    pub fn set_modifiers(&mut self, modifiers: ModifiersState) {
        self.held_modifiers = modifiers;
        self.modifiers.set_modifiers(modifiers);
    }

    /// Route one key event.
    pub fn key(&mut self, event: &UiKeyEvent) -> InputRoute {
        if self.is_chord(event) {
            self.chord_held = true;
            self.toggle_overlay();
            return InputRoute::Toggled;
        }
        if event.is_release() && self.chord_held {
            // The chord's release belongs to the local UI; forwarding it would
            // send an up the host never saw a down for.
            if is_d(event.physical) {
                self.chord_held = false;
            }
            return InputRoute::Dropped;
        }

        // Locks toggle from their own press even while watching, so becoming
        // controller does not inherit a Caps/Num state the keyboard left on.
        let pressed = matches!(event.action, KeyAction::Down | KeyAction::Repeat);
        self.modifiers
            .note_key(event.physical, pressed, event.action == KeyAction::Repeat);

        if !self.is_controller() {
            return InputRoute::Dropped;
        }

        let Some(mapped) = map_parts(
            self.mode,
            event.logical.as_ref(),
            event.physical,
            event.text.as_deref(),
            event.action,
            &mut self.modifiers,
        ) else {
            return InputRoute::Dropped;
        };

        match event.action {
            KeyAction::Down => {
                let identity = KeyIdentity::of(event.physical, &mapped);
                if !self.held_keys.iter().any(|held| held.identity == identity) {
                    self.held_keys.push(HeldKey {
                        identity,
                        key: mapped.clone(),
                    });
                }
            }
            KeyAction::Up => {
                let identity = KeyIdentity::of(event.physical, &mapped);
                self.held_keys.retain(|held| held.identity != identity);
            }
            KeyAction::Repeat => {}
        }

        InputRoute::Send(InputMessage::Key(key_input(self.window, &mapped)))
    }

    /// Route pointer motion, in millionths of the window's width and height.
    pub fn pointer_motion(&mut self, x: u32, y: u32) -> InputRoute {
        if !self.is_controller() {
            return InputRoute::Dropped;
        }
        self.pointer = (x.min(1_000_000), y.min(1_000_000));
        InputRoute::Send(InputMessage::Pointer(PointerInput {
            window: self.window,
            x: self.pointer.0,
            y: self.pointer.1,
            kind: PointerKind::Motion,
            button: 0,
            amount: 0,
        }))
    }

    /// Route a button press or release at the last pointer position.
    pub fn pointer_button(&mut self, button: u8, pressed: bool) -> InputRoute {
        if !self.is_controller() {
            return InputRoute::Dropped;
        }
        if pressed {
            self.held_buttons.insert(button, self.pointer);
        } else {
            self.held_buttons.remove(&button);
        }
        InputRoute::Send(InputMessage::Pointer(PointerInput {
            window: self.window,
            x: self.pointer.0,
            y: self.pointer.1,
            kind: if pressed {
                PointerKind::ButtonDown
            } else {
                PointerKind::ButtonUp
            },
            button,
            amount: 0,
        }))
    }

    /// Route a scroll step. `amount` is thousandths of a step.
    pub fn scroll(&mut self, horizontal: bool, amount: i32) -> InputRoute {
        if !self.is_controller() || amount == 0 {
            return InputRoute::Dropped;
        }
        InputRoute::Send(InputMessage::Pointer(PointerInput {
            window: self.window,
            x: self.pointer.0,
            y: self.pointer.1,
            kind: if horizontal {
                PointerKind::ScrollHorizontal
            } else {
                PointerKind::ScrollVertical
            },
            button: 0,
            amount,
        }))
    }

    fn is_chord(&self, event: &UiKeyEvent) -> bool {
        event.is_press()
            && !self.chord_held
            && is_d(event.physical)
            && self.held_modifiers.control_key()
            && self.held_modifiers.shift_key()
    }

    fn release_held(&mut self) -> Vec<InputMessage> {
        let mut releases: Vec<InputMessage> = self
            .held_keys
            .drain(..)
            .map(|held| {
                let mut key = held.key.clone();
                key.action = KeyAction::Up;
                key.modifiers = 0;
                key.text = None;
                InputMessage::Key(key_input(self.window, &key))
            })
            .collect();
        for (button, (x, y)) in std::mem::take(&mut self.held_buttons) {
            releases.push(InputMessage::Pointer(PointerInput {
                window: self.window,
                x,
                y,
                kind: PointerKind::ButtonUp,
                button,
                amount: 0,
            }));
        }
        releases
    }
}

/// What [`ControlUi::resolve_request`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestDecision {
    /// The host-assigned id to echo, when a request was pending.
    pub request_id: Option<u64>,
    /// True when the lease was handed to the requester.
    pub accepted: bool,
    /// Held input to release before the decision is sent.
    pub releases: Vec<InputMessage>,
}

impl RequestDecision {
    fn none() -> Self {
        Self {
            request_id: None,
            accepted: false,
            releases: Vec::new(),
        }
    }
}

/// A reason a lease can end, for the local menu's line.
pub fn release_reason_label(reason: u16) -> &'static str {
    match reason {
        CONTROL_RELEASE_RELEASED => "released",
        nesprotocol::v4::input::CONTROL_RELEASE_TIMEOUT => "timed out",
        nesprotocol::v4::input::CONTROL_RELEASE_DISCONNECT => "disconnected",
        nesprotocol::v4::input::CONTROL_RELEASE_REVOKED => "revoked",
        _ => "ended",
    }
}

fn key_input(window: RemoteWindowId, key: &MappedKey) -> KeyInput {
    KeyInput {
        window,
        mode: key.mode.input_mode(),
        action: key.action,
        symbol: key.symbol,
        usage: key.usage,
        modifiers: key.modifiers,
        text: key.text.clone(),
    }
}

fn is_d(physical: Option<PhysicalKey>) -> bool {
    physical.is_some_and(|physical| physical == PhysicalKey::Code(KeyCode::KeyD))
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::keyboard::{Key, KeyCode};

    fn ui(window: RemoteWindowId) -> ControlUi {
        ControlUi::new(window)
    }

    fn key(physical: KeyCode, logical: Key, text: Option<&str>, action: KeyAction) -> UiKeyEvent {
        UiKeyEvent {
            logical: Some(logical),
            physical: Some(PhysicalKey::Code(physical)),
            text: text.map(str::to_owned),
            action,
        }
    }

    fn a_down() -> UiKeyEvent {
        key(
            KeyCode::KeyA,
            Key::Character("a".into()),
            Some("a"),
            KeyAction::Down,
        )
    }

    fn chord(action: KeyAction) -> UiKeyEvent {
        let text = match action {
            KeyAction::Down => Some("D"),
            _ => None,
        };
        key(KeyCode::KeyD, Key::Character("D".into()), text, action)
    }

    #[test]
    fn a_new_presenter_starts_as_a_viewer() {
        let ui = ui(7);
        assert_eq!(ui.window(), 7);
        assert_eq!(ui.state(), ControlState::Viewer);
        assert_eq!(ui.mode(), KeyMode::Logical);
        assert!(!ui.is_controller());
        assert!(!ui.overlay_open());
        assert_eq!(ui.lease(), None);
    }

    /// A viewer's key and pointer events have no route at all: nothing is
    /// sent, and the state machine does not record them as held.
    #[test]
    fn a_viewers_input_is_dropped() {
        let mut ui = ui(7);
        assert_eq!(ui.key(&a_down()), InputRoute::Dropped);
        assert_eq!(ui.pointer_motion(500_000, 500_000), InputRoute::Dropped);
        assert_eq!(ui.pointer_button(0, true), InputRoute::Dropped);
        assert_eq!(ui.scroll(false, 1000), InputRoute::Dropped);
    }

    #[test]
    fn a_granted_lease_switches_that_presenter_to_controller() {
        let mut ui = ui(7);
        assert!(
            !ui.granted(41),
            "a grant with no request in flight is not this presenter's lease"
        );

        let request_id = ui.request_control().expect("a viewer may ask");
        assert_eq!(ui.state(), ControlState::Requesting { request_id });
        assert_eq!(
            ui.request_control(),
            None,
            "a second request while one is in flight sends nothing"
        );
        assert!(ui.granted(41), "the answer to its own request applies");
        assert_eq!(ui.state(), ControlState::Controller { lease: 41 });
        assert_eq!(ui.lease(), Some(41));
        assert!(ui.is_controller());

        let mapped = ui.key(&a_down());
        let InputRoute::Send(InputMessage::Key(key)) = mapped else {
            panic!("a controller's key is sent, got {mapped:?}");
        };
        assert_eq!(key.window, 7, "the remote window, not the native one");
        assert_eq!(key.mode, nesprotocol::v4::input::InputMode::Logical);
        assert_eq!(key.action, KeyAction::Down);
        assert_eq!(key.symbol, 'a' as u32);
    }

    #[test]
    fn a_revoked_or_ended_lease_returns_it_to_viewer_and_releases_keys() {
        let mut ui = ui(7);
        ui.request_control().expect("a viewer may ask");
        ui.granted(9);

        let InputRoute::Send(InputMessage::Key(_)) = ui.key(&a_down()) else {
            panic!("a held key goes to the host");
        };
        let InputRoute::Send(InputMessage::Pointer(_)) = ui.pointer_button(0, true) else {
            panic!("a held button goes to the host");
        };

        let releases = ui.lose_control();
        assert_eq!(ui.state(), ControlState::Viewer);
        assert_eq!(ui.lease(), None);
        assert!(!ui.is_controller());

        let keys: Vec<&KeyInput> = releases
            .iter()
            .filter_map(|release| match release {
                InputMessage::Key(key) => Some(key),
                _ => None,
            })
            .collect();
        let buttons: Vec<&PointerInput> = releases
            .iter()
            .filter_map(|release| match release {
                InputMessage::Pointer(pointer) => Some(pointer),
                _ => None,
            })
            .collect();
        assert_eq!(keys.len(), 1, "the held key is released");
        assert_eq!(keys[0].action, KeyAction::Up);
        assert_eq!(keys[0].symbol, 'a' as u32);
        assert_eq!(keys[0].modifiers, 0, "no stale modifiers on a release");
        assert_eq!(buttons.len(), 1, "the held button is released");
        assert_eq!(buttons[0].kind, PointerKind::ButtonUp);

        assert_eq!(
            ui.key(&a_down()),
            InputRoute::Dropped,
            "after losing the lease the presenter captures nothing"
        );
        assert!(
            ui.lose_control().is_empty(),
            "a second loss releases nothing"
        );
    }

    #[test]
    fn ctrl_shift_d_opens_the_control_overlay_without_sending_input() {
        let mut ui = ui(7);
        ui.set_modifiers(ModifiersState::CONTROL | ModifiersState::SHIFT);

        assert_eq!(ui.key(&chord(KeyAction::Down)), InputRoute::Toggled);
        assert!(ui.overlay_open(), "the overlay opened");
        assert_eq!(
            ui.key(&chord(KeyAction::Up)),
            InputRoute::Dropped,
            "the chord's release is local, never an up to the host"
        );
        assert!(ui.overlay_open(), "a release does not toggle it back");

        assert_eq!(ui.key(&chord(KeyAction::Down)), InputRoute::Toggled);
        assert!(!ui.overlay_open(), "a second chord closes it");
        assert_eq!(ui.key(&chord(KeyAction::Up)), InputRoute::Dropped);

        // The same chord while driving is still local UI, and the D down it
        // swallowed is not left held.
        ui.request_control().expect("a viewer may ask");
        ui.granted(3);
        assert_eq!(ui.key(&chord(KeyAction::Down)), InputRoute::Toggled);
        assert_eq!(ui.key(&chord(KeyAction::Up)), InputRoute::Dropped);
        assert!(ui.lose_control().is_empty(), "the chord left no key held");
    }

    /// The local menu names the action each state offers, and the cursor
    /// toggle is independent of the lease.
    #[test]
    fn the_overlay_names_the_action_for_each_state() {
        let mut ui = ui(7);
        assert_eq!(
            ui.overlay_lines(),
            vec!["Request control", "Hide remote cursors"]
        );

        ui.request_control().expect("a viewer may ask");
        assert_eq!(
            ui.overlay_lines(),
            vec!["Requesting control...", "Hide remote cursors"]
        );

        ui.granted(2);
        assert_eq!(
            ui.overlay_lines(),
            vec!["Release control", "Hide remote cursors"]
        );

        ui.pending_request(12);
        assert_eq!(
            ui.overlay_lines(),
            vec![
                "Grant control",
                "Decline request",
                "Release control",
                "Hide remote cursors"
            ]
        );

        ui.toggle_remote_cursors();
        assert!(ui.cursors_hidden());
        assert!(ui.overlay_lines().contains(&"Show remote cursors"));
    }

    /// Declining keeps the lease and sends nothing; accepting hands it away
    /// and releases everything first.
    #[test]
    fn a_pending_request_is_answered_without_stealing_a_drag() {
        let mut ui = ui(7);
        ui.request_control().expect("a viewer may ask");
        ui.granted(5);
        let _ = ui.key(&a_down());

        assert!(ui.pending_request(33));
        assert!(ui.is_controller(), "a pending handoff is still control");
        let declined = ui.resolve_request(false);
        assert_eq!(declined.request_id, Some(33));
        assert!(!declined.accepted);
        assert!(declined.releases.is_empty(), "declining drops nothing");
        assert_eq!(ui.state(), ControlState::Controller { lease: 5 });

        assert!(ui.pending_request(34));
        let accepted = ui.resolve_request(true);
        assert_eq!(accepted.request_id, Some(34));
        assert!(accepted.accepted);
        assert_eq!(accepted.releases.len(), 1, "the held key is released first");
        assert_eq!(ui.state(), ControlState::Viewer);
        assert!(!ui.is_controller());
    }

    /// Physical mode maps the position, and the remote window id follows the
    /// presenter rather than the native window.
    #[test]
    fn a_controller_maps_in_the_selected_mode() {
        let mut ui = ui(11);
        ui.request_control().expect("a viewer may ask");
        ui.granted(1);
        ui.set_mode(KeyMode::Physical);

        let route = ui.key(&key(
            KeyCode::KeyW,
            Key::Character("w".into()),
            None,
            KeyAction::Down,
        ));
        let InputRoute::Send(InputMessage::Key(key)) = route else {
            panic!("a controller's key is sent");
        };
        assert_eq!(key.mode, nesprotocol::v4::input::InputMode::Physical);
        assert_eq!(key.usage, 0x1a, "USB HID Keyboard W");
        assert_eq!(key.text, None, "a physical key stays a held key");
        assert_eq!(key.window, 11);
    }

    #[test]
    fn focus_loss_releases_every_held_input_and_closes_the_menu() {
        let mut ui = ui(7);
        ui.request_control().expect("a viewer may ask");
        ui.granted(2);
        ui.toggle_overlay();
        let _ = ui.key(&a_down());
        let _ = ui.pointer_motion(250_000, 750_000);
        let _ = ui.pointer_button(2, true);

        let releases = ui.focus_lost();
        assert_eq!(releases.len(), 2, "one key and one button");
        assert_eq!(ui.state(), ControlState::Viewer);
        assert!(!ui.overlay_open(), "the menu closes with the lease");
        assert_eq!(ui.key(&a_down()), InputRoute::Dropped);
    }
}
