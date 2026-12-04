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
use std::time::{Duration, Instant};

use nesclient::v4::InputMessage;
use nespaint::{Bounds, Corners, Fill, Quad, Rgba, Scene, Text, TextStyle};
use nesprotocol::v4::ids::WindowId as RemoteWindowId;
use nesprotocol::v4::input::{
    CONTROL_RELEASE_RELEASED, CursorPresence, KeyAction, KeyInput, PointerInput, PointerKind,
};
use winit::event::{ElementState, Ime, KeyEvent};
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

/// A command the local control menu offers.
///
/// The menu is UI only: the app turns one of these into a lease message (or a
/// local toggle), never into game input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    /// `R`: ask for the lease as a viewer, give it up otherwise.
    RequestOrRelease,
    /// `G`: accept the relayed request and hand the lease over.
    Grant,
    /// `D`: decline the relayed request and keep the lease.
    Decline,
    /// `H`: show or hide remote cursors (local rendering only).
    ToggleCursors,
}

/// What one input event asks the caller to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputRoute {
    /// Nothing to send: a viewer's event, an unmapped key, the overlay chord
    /// or a menu key.
    Dropped,
    /// `Ctrl+Shift+D` opened the control menu. It never closes it and no input
    /// was sent.
    Toggled,
    /// A menu key asked for a control command. No game input was sent.
    Menu(MenuAction),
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
    /// Menu keys whose press was consumed locally, so their release is too.
    menu_held: Vec<PhysicalKey>,
    /// True while an input method is composing. The raw key events are feeding
    /// that composition, not the game; forwarding them and then the committed
    /// text would type the same character twice.
    preedit_active: bool,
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
            menu_held: Vec::new(),
            preedit_active: false,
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

    /// Whether an input method is composing text.
    ///
    /// While true, key events feed the composition and must not also reach the
    /// game; the commit is delivered as text when it arrives.
    pub fn preedit_active(&self) -> bool {
        self.preedit_active
    }

    /// The menu as the text [`crate::debug_overlay::DebugOverlay::control`]
    /// draws, one command per line.
    pub fn control_menu_text(&self) -> String {
        self.overlay_lines().join("\n")
    }

    pub fn toggle_overlay(&mut self) {
        self.overlay = !self.overlay;
        if !self.overlay {
            // A closed menu must not keep swallowing later presses of the
            // keys it used while it was open.
            self.menu_held.clear();
        }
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

    /// Acknowledge a grant no request of ours is waiting for, then hand it
    /// straight back.
    ///
    /// A grant is unicast: ignoring it would leave the host believing this
    /// client controls the window while the presenter captures nothing, until
    /// the 900 s idle timeout. Recording the lease first lets the release name
    /// it, and every held input is released before the hand-back.
    pub fn acknowledge_grant(&mut self, lease: u64) -> Vec<InputMessage> {
        self.lease = Some(lease);
        self.state = ControlState::Controller { lease };
        self.leave()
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
        self.menu_held.clear();
        // A composition belongs to the lease it started under. Carrying it
        // into the next control session would suppress ordinary keys until the
        // IME happened to send a Disabled event.
        self.preedit_active = false;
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
            ControlState::Viewer => lines.push("Request control [R]"),
            ControlState::Requesting { .. } => lines.push("Requesting control... [R cancels]"),
            ControlState::Controller { .. } => lines.push("Release control [R]"),
            ControlState::PendingRequest { .. } => {
                lines.push("Grant control [G]");
                lines.push("Decline request [D]");
                lines.push("Release control [R]");
            }
        }
        lines.push(if self.cursors_hidden {
            "Show remote cursors [H]"
        } else {
            "Hide remote cursors [H]"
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
        // Swallow only the chord's own D release. Another key released while
        // the chord is still held must still reach the host, or it is stuck.
        if event.is_release() && self.chord_held && is_d(event.physical) {
            self.chord_held = false;
            return InputRoute::Dropped;
        }
        // An active composition owns new key presses: its keys edit the
        // preedit, and the committed text arrives separately. Releases still go
        // through: a key or modifier that was held when the composition began
        // must not stay down on the host. A duplicate up is harmless.
        if self.preedit_active && !event.is_release() {
            return InputRoute::Dropped;
        }
        // A menu key's release and repeat are local too.
        if let Some(physical) = event.physical
            && self.menu_held.contains(&physical)
        {
            if event.is_release() {
                self.menu_held.retain(|held| *held != physical);
            }
            return InputRoute::Dropped;
        }
        if self.overlay && event.is_press() && menu_modifiers_clear(self.held_modifiers) {
            if let Some(action) = menu_action(event.physical) {
                if let Some(physical) = event.physical {
                    self.menu_held.push(physical);
                }
                return InputRoute::Menu(action);
            }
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

    /// Route one IME event.
    ///
    /// A non-empty preedit starts a composition and suppresses raw key
    /// forwarding until it ends. A commit clears that state and sends the
    /// committed text; `Disabled` clears it and resumes ordinary keys. A
    /// preedit itself is never sent: it is text the person is still editing.
    pub fn ime_event(&mut self, event: &Ime) -> InputRoute {
        match event {
            Ime::Preedit(text, _) => {
                self.preedit_active = !text.is_empty();
                InputRoute::Dropped
            }
            Ime::Commit(_) => {
                self.preedit_active = false;
                match crate::input::map_ime(event) {
                    Some(text) => self.ime_text(&text),
                    None => InputRoute::Dropped,
                }
            }
            Ime::Disabled => {
                self.preedit_active = false;
                InputRoute::Dropped
            }
            _ => InputRoute::Dropped,
        }
    }

    /// Route one IME commit as text for this window.
    ///
    /// The host has no text-input manager, so a commit is sent as a key event
    /// carrying the text and no position; nescope turns it into a text tap. Only
    /// a controller's commit is sent. A preedit never reaches here: it is the
    /// composition still being edited.
    pub fn ime_text(&mut self, text: &str) -> InputRoute {
        if !self.is_controller() || text.is_empty() {
            return InputRoute::Dropped;
        }
        let Some(mapped) = map_parts(
            self.mode,
            None,
            None,
            Some(text),
            KeyAction::Down,
            &mut self.modifiers,
        ) else {
            return InputRoute::Dropped;
        };
        InputRoute::Send(InputMessage::Key(key_input(self.window, &mapped)))
    }

    /// Route pointer motion, in millionths of the window's width and height.
    ///
    /// The position is recorded even for a viewer: it is that presenter's own
    /// cursor presence, which the host relays without applying it as input.
    pub fn pointer_motion(&mut self, x: u32, y: u32) -> InputRoute {
        self.pointer = (x.min(1_000_000), y.min(1_000_000));
        if !self.is_controller() {
            return InputRoute::Dropped;
        }
        InputRoute::Send(InputMessage::Pointer(PointerInput {
            window: self.window,
            x: self.pointer.0,
            y: self.pointer.1,
            kind: PointerKind::Motion,
            button: 0,
            amount: 0,
        }))
    }

    /// The last pointer position this presenter saw, in millionths.
    pub fn pointer(&self) -> (u32, u32) {
        self.pointer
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

/// The menu command a physical key names, when it names one.
fn menu_action(physical: Option<PhysicalKey>) -> Option<MenuAction> {
    match physical {
        Some(PhysicalKey::Code(KeyCode::KeyR)) => Some(MenuAction::RequestOrRelease),
        Some(PhysicalKey::Code(KeyCode::KeyG)) => Some(MenuAction::Grant),
        Some(PhysicalKey::Code(KeyCode::KeyD)) => Some(MenuAction::Decline),
        Some(PhysicalKey::Code(KeyCode::KeyH)) => Some(MenuAction::ToggleCursors),
        _ => None,
    }
}

/// Whether the menu shortcuts may fire: Ctrl/Alt/Logo belong to other chords.
fn menu_modifiers_clear(modifiers: ModifiersState) -> bool {
    !modifiers.control_key() && !modifiers.alt_key() && !modifiers.super_key()
}

/// The presence bitmask bit for a wire button number.
///
/// Bit 7 is the protocol's "cursor left" marker, so only buttons 0..=6 have a
/// presence bit. A higher button still travels as input; it simply has no
/// representation in the presence mask.
pub(crate) fn presence_button_bit(button: u8) -> Option<u8> {
    if button < 7 { Some(1 << button) } else { None }
}

/// The fastest rate at which one client sends pointer presence.
///
/// Presence is display, not input: a viewer cannot act on more than a few
/// dozen cursor updates a second, and each one occupies the ordered control
/// queue that also carries releases. Motion is coalesced to the latest
/// position and sent no faster than this; a button change or cursor exit is
/// sent immediately.
const PRESENCE_SEND_INTERVAL: Duration = Duration::from_millis(33);

/// One presenter's cursor presence: its buttons, latest position and send rate.
///
/// This is shared by a multi-window presenter and the single-window app so
/// both publish the same fixed point, with the same coalescing and the same
/// rate limit. `connection` is always 0 on the wire: only the host knows the
/// client's connection id.
#[derive(Debug)]
pub(crate) struct PresenceTracker {
    buttons: u8,
    pending: Option<CursorPresence>,
    last_sent: Option<Instant>,
}

impl PresenceTracker {
    pub(crate) fn new() -> Self {
        Self {
            buttons: 0,
            pending: None,
            last_sent: None,
        }
    }

    /// Record a button press or release in the presence mask. The mask is
    /// independent of the input route: a viewer's click is still shown held.
    pub(crate) fn set_button(&mut self, button: u8, pressed: bool) {
        if let Some(bit) = presence_button_bit(button) {
            if pressed {
                self.buttons |= bit;
            } else {
                self.buttons &= !bit;
            }
        }
    }

    /// Remember the latest position for `window`, coalescing any earlier one.
    ///
    /// Returns `false` when the remote id does not fit the wire's `u32` window
    /// field; nothing is queued in that case.
    pub(crate) fn queue(
        &mut self,
        window: RemoteWindowId,
        pointer: (u32, u32),
        removed: bool,
    ) -> bool {
        let Ok(window) = u32::try_from(window) else {
            tracing::warn!(
                window,
                "cursor presence cannot name a window id wider than u32"
            );
            return false;
        };
        self.pending = Some(CursorPresence {
            connection: 0,
            window,
            x: pointer.0,
            y: pointer.1,
            buttons: self.buttons,
            removed,
        });
        true
    }

    /// The newest queued presence, if any has not been sent.
    ///
    /// Test-facing: the production paths only need [`Self::take_due`].
    #[cfg(test)]
    pub(crate) fn pending(&self) -> Option<CursorPresence> {
        self.pending
    }

    /// Take the queued presence when the rate allows, when `force`d, or when
    /// it is a removal. Records the send time, so the caller must actually
    /// send what it gets.
    pub(crate) fn take_due(&mut self, force: bool, now: Instant) -> Option<CursorPresence> {
        let presence = self.pending?;
        let due = force
            || presence.removed
            || self
                .last_sent
                .is_none_or(|last| now.duration_since(last) >= PRESENCE_SEND_INTERVAL);
        if !due {
            return None;
        }
        self.pending = None;
        self.last_sent = Some(now);
        Some(presence)
    }
}

/// Draw one presenter's open control menu at the top-left of its window.
///
/// The `ControlUi` builds the lines; this is only presentation. `scale` is the
/// window's scale factor, so the menu's logical size is stable across displays.
/// Nothing is drawn for an empty menu, which is also what a closed one builds.
pub(crate) fn draw_control_menu(menu: &str, scale: f32, text: &mut Text, scene: &mut Scene) {
    const PAD: f32 = 8.0;
    const LINE_H: f32 = 18.0;
    const WIDTH: f32 = 220.0;
    const MARGIN: f32 = 12.0;

    let lines: Vec<&str> = menu.lines().filter(|line| !line.is_empty()).collect();
    if lines.is_empty() {
        return;
    }
    let height = PAD * 2.0 + LINE_H * lines.len() as f32;
    let bounds = Bounds::new(MARGIN, MARGIN, WIDTH, height);
    scene.quad(
        Quad::new(
            bounds,
            Corners::circular(6.0),
            Fill::solid(Rgba([0.0, 0.0, 0.0, 0.78])),
        )
        .bordered(1.0, Fill::solid(Rgba([0.35, 0.36, 0.42, 0.9]))),
    );
    let style = TextStyle::new("Geist", 600, 12.0);
    let mut y = MARGIN + PAD;
    let layout = |line: &str, text: &mut Text| text.layout(line, &style, None, scale);
    for line in lines {
        let laid_out = layout(line, text);
        text.paint(
            scene,
            &laid_out,
            [MARGIN + PAD, y],
            Rgba([0.93, 0.93, 0.95, 0.95]),
        );
        y += LINE_H;
    }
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

    /// A plain (unmodified) menu key event.
    fn menu_key(code: KeyCode, action: KeyAction) -> UiKeyEvent {
        let character = match code {
            KeyCode::KeyR => "r",
            KeyCode::KeyG => "g",
            KeyCode::KeyD => "d",
            KeyCode::KeyH => "h",
            _ => "?",
        };
        key(code, Key::Character(character.into()), None, action)
    }

    #[test]
    fn the_control_menu_draws_only_when_it_has_lines() {
        use nespaint::{Scene, Text};

        let mut text = Text::geist();
        let mut scene = Scene::new();
        draw_control_menu(
            "Release control [R]\nHide remote cursors [H]",
            1.0,
            &mut text,
            &mut scene,
        );
        assert!(
            scene.primitives.len() >= 3,
            "one panel and two labels are drawn, got {}",
            scene.primitives.len()
        );

        let mut closed = Scene::new();
        draw_control_menu("", 1.0, &mut text, &mut closed);
        assert!(closed.primitives.is_empty(), "a closed menu draws nothing");
    }

    #[test]
    fn presence_is_published_and_coalesced_to_the_latest_position() {
        let mut presence = PresenceTracker::new();
        presence.set_button(0, true);

        assert!(presence.queue(7, (100_000, 200_000), false));
        assert!(
            presence.queue(7, (300_000, 400_000), false),
            "the newest position replaces the queued one"
        );

        let queued = presence.pending().expect("one presence is waiting");
        assert_eq!(queued.connection, 0, "the host fills in the connection id");
        assert_eq!(
            (queued.window, queued.x, queued.y),
            (7, 300_000, 400_000),
            "the latest position for its own window"
        );
        assert_eq!(queued.buttons, 0b1, "the held button is reported");
        assert!(!queued.removed);
    }

    #[test]
    fn presence_is_rate_limited_but_forced_and_removal_go_at_once() {
        let start = Instant::now();
        let mut presence = PresenceTracker::new();

        presence.queue(7, (1, 2), false);
        assert!(
            presence.take_due(false, start).is_some(),
            "the first update goes immediately"
        );

        presence.queue(7, (3, 4), false);
        assert!(
            presence
                .take_due(false, start + Duration::from_millis(1))
                .is_none(),
            "motion inside the interval is coalesced, not sent"
        );
        assert!(
            presence
                .take_due(true, start + Duration::from_millis(1))
                .is_some(),
            "a button change forces the latest position through"
        );

        presence.queue(7, (5, 6), true);
        assert!(
            presence
                .take_due(false, start + Duration::from_millis(2))
                .is_some(),
            "a removal is never rate-limited"
        );
        assert!(presence.pending().is_none());
    }

    #[test]
    fn a_consumed_presence_is_drawn_and_h_hides_it_without_forgetting_it() {
        use crate::multi::cursors::RemoteCursors;
        use nespaint::{Bounds, Scene, Text};

        let mut cursors = RemoteCursors::new();
        assert!(cursors.update(CursorPresence {
            connection: 1,
            window: 7,
            x: 500_000,
            y: 500_000,
            buttons: 0,
            removed: false,
        }));
        let mut control = ControlUi::new(7);
        let area = Bounds::new(0.0, 0.0, 800.0, 600.0);
        let mut text = Text::geist();

        let mut shown = Scene::new();
        cursors.draw(
            7,
            area,
            control.cursors_hidden(),
            &mut text,
            1.0,
            &mut shown,
        );
        assert!(
            !shown.primitives.is_empty(),
            "the consumed presence is drawn"
        );

        control.toggle_remote_cursors();
        let mut hidden = Scene::new();
        cursors.draw(
            7,
            area,
            control.cursors_hidden(),
            &mut text,
            1.0,
            &mut hidden,
        );
        assert!(hidden.primitives.is_empty(), "H suppresses drawing only");
        assert_eq!(cursors.len(), 1, "the cursor is still known");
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
        assert_eq!(
            ui.pointer(),
            (500_000, 500_000),
            "a viewer still tracks its pointer: that is the presence it sends"
        );
    }

    #[test]
    fn an_ime_commit_is_text_and_only_for_the_controller() {
        let mut ui = ui(7);
        assert_eq!(
            ui.ime_text("日本"),
            InputRoute::Dropped,
            "a viewer's commit is not sent"
        );
        ui.request_control().expect("a viewer may ask");
        ui.granted(1);

        let InputRoute::Send(InputMessage::Key(key)) = ui.ime_text("日本") else {
            panic!("a controller's commit is sent as text");
        };
        assert_eq!(key.window, 7);
        assert_eq!(key.action, KeyAction::Down);
        assert_eq!(key.text.as_deref(), Some("日本"));
        assert_eq!((key.symbol, key.usage), (0, 0), "a commit has no position");
        assert_eq!(ui.ime_text(""), InputRoute::Dropped);
    }

    #[test]
    fn a_preedit_suppresses_keys_until_commit_or_disable() {
        use winit::event::Ime;

        let mut ui = ui(7);
        ui.request_control().expect("a viewer may ask");
        ui.granted(1);
        assert!(matches!(ui.key(&a_down()), InputRoute::Send(_)));

        assert_eq!(
            ui.ime_event(&Ime::Preedit("に".into(), Some((0, 1)))),
            InputRoute::Dropped
        );
        assert!(ui.preedit_active(), "the composition is in progress");
        assert_eq!(
            ui.key(&a_down()),
            InputRoute::Dropped,
            "raw keys edit the preedit and must not also reach the game"
        );

        let InputRoute::Send(InputMessage::Key(key)) = ui.ime_event(&Ime::Commit("日本".into()))
        else {
            panic!("a commit is sent as text");
        };
        assert_eq!(key.text.as_deref(), Some("日本"));
        assert!(!ui.preedit_active(), "the commit ends the composition");
        assert!(
            matches!(ui.key(&a_down()), InputRoute::Send(_)),
            "ordinary keys resume after the commit"
        );

        ui.ime_event(&Ime::Preedit("か".into(), Some((0, 1))));
        assert!(ui.preedit_active());
        assert_eq!(ui.key(&a_down()), InputRoute::Dropped);
        assert_eq!(ui.ime_event(&Ime::Disabled), InputRoute::Dropped);
        assert!(
            !ui.preedit_active(),
            "disabling the IME ends the composition"
        );
        assert!(
            matches!(ui.key(&a_down()), InputRoute::Send(_)),
            "ordinary keys resume after the IME is disabled"
        );

        // The local chord still opens the menu while composing: it is UI, not
        // game input, and the user must be able to reach it.
        ui.ime_event(&Ime::Preedit("か".into(), Some((0, 1))));
        ui.set_modifiers(ModifiersState::CONTROL | ModifiersState::SHIFT);
        assert_eq!(ui.key(&chord(KeyAction::Down)), InputRoute::Toggled);
        assert!(ui.overlay_open());
    }

    #[test]
    fn a_key_held_before_a_preedit_is_released_during_it() {
        use winit::event::Ime;

        let mut ui = ui(7);
        ui.request_control().expect("a viewer may ask");
        ui.granted(1);
        ui.set_modifiers(ModifiersState::SHIFT);

        let shift_down = key(
            KeyCode::ShiftLeft,
            Key::Named(winit::keyboard::NamedKey::Shift),
            None,
            KeyAction::Down,
        );
        assert!(matches!(ui.key(&shift_down), InputRoute::Send(_)));
        assert!(matches!(ui.key(&a_down()), InputRoute::Send(_)));

        ui.ime_event(&Ime::Preedit("に".into(), Some((0, 1))));
        assert!(ui.preedit_active());

        // The key that was held before the composition still comes up.
        let a_up = key(
            KeyCode::KeyA,
            Key::Character("a".into()),
            None,
            KeyAction::Up,
        );
        let InputRoute::Send(InputMessage::Key(mapped)) = ui.key(&a_up) else {
            panic!("a held key's release is forwarded during a preedit");
        };
        assert_eq!(mapped.action, KeyAction::Up);
        assert_eq!(mapped.window, 7);
        assert_eq!(mapped.symbol, 'a' as u32);

        // The modifier held across the start of the composition comes up too,
        // with its own bit cleared from the mask.
        let InputRoute::Send(InputMessage::Key(mapped)) = ui.key(&key(
            KeyCode::ShiftLeft,
            Key::Named(winit::keyboard::NamedKey::Shift),
            None,
            KeyAction::Up,
        )) else {
            panic!("a held modifier's release is forwarded during a preedit");
        };
        assert_eq!(mapped.action, KeyAction::Up);
        assert_eq!(mapped.modifiers, 0, "the released Shift bit is cleared");

        assert_eq!(
            ui.key(&a_down()),
            InputRoute::Dropped,
            "a new press during the composition is still dropped"
        );
    }

    #[test]
    fn losing_the_lease_clears_the_preedit() {
        use winit::event::Ime;

        let mut ui = ui(7);
        ui.request_control().expect("a viewer may ask");
        ui.granted(1);
        ui.ime_event(&Ime::Preedit("に".into(), Some((0, 1))));
        assert!(ui.preedit_active());
        let releases = ui.focus_lost();
        assert!(releases.is_empty(), "nothing was held when focus was lost");
        assert_eq!(ui.state(), ControlState::Viewer);
        assert!(!ui.preedit_active(), "focus loss ends the composition");

        ui.request_control().expect("a viewer may ask again");
        ui.granted(2);
        assert!(
            matches!(ui.key(&a_down()), InputRoute::Send(_)),
            "regaining control accepts ordinary keys again"
        );

        ui.ime_event(&Ime::Preedit("に".into(), Some((0, 1))));
        assert!(ui.preedit_active());
        ui.lose_control();
        assert!(
            !ui.preedit_active(),
            "losing the lease ends the composition"
        );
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
        assert!(ui.overlay_open(), "a release does not close it");

        assert_eq!(
            ui.key(&chord(KeyAction::Down)),
            InputRoute::Toggled,
            "a second chord closes the menu"
        );
        assert!(!ui.overlay_open(), "the chord toggles it closed");
        assert_eq!(ui.key(&chord(KeyAction::Up)), InputRoute::Dropped);
        assert_eq!(
            ui.key(&menu_key(KeyCode::KeyR, KeyAction::Down)),
            InputRoute::Dropped,
            "a closed menu does not swallow R"
        );

        // Reopened while driving: still local UI, and the D down it swallowed
        // is not left held.
        assert_eq!(ui.key(&chord(KeyAction::Down)), InputRoute::Toggled);
        assert_eq!(ui.key(&chord(KeyAction::Up)), InputRoute::Dropped);
        ui.request_control().expect("a viewer may ask");
        ui.granted(3);
        assert_eq!(ui.key(&chord(KeyAction::Down)), InputRoute::Toggled);
        assert_eq!(ui.key(&chord(KeyAction::Up)), InputRoute::Dropped);
        assert!(
            !ui.overlay_open(),
            "the menu closed again without leaving D held"
        );
        assert!(ui.lose_control().is_empty(), "the chord left no key held");
    }

    /// `R`/`G`/`D`/`H` drive the menu while it is open. Their presses and
    /// releases are local, and other keys still reach the game.
    #[test]
    fn the_open_menu_binds_requests_grants_declines_and_cursors() {
        let mut ui = ui(7);
        ui.set_modifiers(ModifiersState::CONTROL | ModifiersState::SHIFT);
        assert_eq!(ui.key(&chord(KeyAction::Down)), InputRoute::Toggled);
        assert_eq!(ui.key(&chord(KeyAction::Up)), InputRoute::Dropped);
        ui.set_modifiers(ModifiersState::empty());

        // Viewer: R asks for control.
        assert_eq!(
            ui.key(&menu_key(KeyCode::KeyR, KeyAction::Down)),
            InputRoute::Menu(MenuAction::RequestOrRelease)
        );
        assert_eq!(
            ui.key(&menu_key(KeyCode::KeyR, KeyAction::Up)),
            InputRoute::Dropped,
            "the menu key's release is local"
        );

        // H toggles cursors without a lease.
        assert_eq!(
            ui.key(&menu_key(KeyCode::KeyH, KeyAction::Down)),
            InputRoute::Menu(MenuAction::ToggleCursors)
        );
        assert_eq!(
            ui.key(&menu_key(KeyCode::KeyH, KeyAction::Up)),
            InputRoute::Dropped
        );

        // A controller still gets G/D, and a non-menu key is still mapped.
        ui.request_control().expect("a viewer may ask");
        ui.granted(3);
        assert_eq!(
            ui.key(&menu_key(KeyCode::KeyG, KeyAction::Down)),
            InputRoute::Menu(MenuAction::Grant)
        );
        assert_eq!(
            ui.key(&menu_key(KeyCode::KeyG, KeyAction::Up)),
            InputRoute::Dropped
        );
        assert_eq!(
            ui.key(&menu_key(KeyCode::KeyD, KeyAction::Down)),
            InputRoute::Menu(MenuAction::Decline)
        );
        assert_eq!(
            ui.key(&menu_key(KeyCode::KeyD, KeyAction::Up)),
            InputRoute::Dropped
        );
        assert!(
            matches!(ui.key(&a_down()), InputRoute::Send(InputMessage::Key(_))),
            "a normal key still plays while the menu is open"
        );
    }

    /// The chord swallows only its own `D` release. A key held before the
    /// chord still releases while the chord is down, or the host keeps it.
    #[test]
    fn the_chord_does_not_swallow_another_keys_release() {
        let mut ui = ui(7);
        ui.request_control().expect("a viewer may ask");
        ui.granted(3);
        let _ = ui.key(&a_down());

        ui.set_modifiers(ModifiersState::CONTROL | ModifiersState::SHIFT);
        assert_eq!(ui.key(&chord(KeyAction::Down)), InputRoute::Toggled);

        let released = ui.key(&key(
            KeyCode::KeyA,
            Key::Character("a".into()),
            None,
            KeyAction::Up,
        ));
        let InputRoute::Send(InputMessage::Key(key)) = released else {
            panic!("the other key's up must still reach the host");
        };
        assert_eq!(key.action, KeyAction::Up);
        assert_eq!(key.symbol, 'a' as u32);

        assert_eq!(ui.key(&chord(KeyAction::Up)), InputRoute::Dropped);
    }

    /// A grant with no request in flight is acknowledged and immediately
    /// handed back; ignoring it would strand the host's lease.
    #[test]
    fn a_grant_with_no_request_is_acknowledged_and_released() {
        let mut ui = ui(7);
        ui.request_control().expect("a viewer may ask");
        ui.granted(9);
        let _ = ui.key(&a_down());
        // Losing focus is what makes the request no longer in flight.
        let _ = ui.focus_lost();
        assert_eq!(ui.state(), ControlState::Viewer);

        let releases = ui.acknowledge_grant(10);
        assert_eq!(ui.state(), ControlState::Viewer);
        assert_eq!(ui.lease(), None);
        assert!(
            releases.is_empty(),
            "focus loss already released the held key"
        );
        // A grant after a fresh focus loss has nothing held, but the caller
        // still sends one ControlReleased for the acknowledged lease.
        assert_eq!(
            ui.state(),
            ControlState::Viewer,
            "the hand-back leaves it a viewer"
        );
    }

    /// The local menu names the action each state offers, and the cursor
    /// toggle is independent of the lease.
    #[test]
    fn the_overlay_names_the_action_for_each_state() {
        let mut ui = ui(7);
        assert_eq!(
            ui.overlay_lines(),
            vec!["Request control [R]", "Hide remote cursors [H]"]
        );

        ui.request_control().expect("a viewer may ask");
        assert_eq!(
            ui.overlay_lines(),
            vec![
                "Requesting control... [R cancels]",
                "Hide remote cursors [H]"
            ]
        );

        ui.granted(2);
        assert_eq!(
            ui.overlay_lines(),
            vec!["Release control [R]", "Hide remote cursors [H]"]
        );

        ui.pending_request(12);
        assert_eq!(
            ui.overlay_lines(),
            vec![
                "Grant control [G]",
                "Decline request [D]",
                "Release control [R]",
                "Hide remote cursors [H]"
            ]
        );

        ui.toggle_remote_cursors();
        assert!(ui.cursors_hidden());
        assert!(ui.overlay_lines().contains(&"Show remote cursors [H]"));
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
