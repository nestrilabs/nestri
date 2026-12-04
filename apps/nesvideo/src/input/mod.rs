//! Client-side key mapping: the same key as the client's layout labels it
//! (logical) and as the physical position it occupies (physical).
//!
//! The wire carries one or the other, never a guess: `MappedKey` fills only the
//! field its mode names, and a key this client cannot resolve is dropped rather
//! than invented. [`map_parts`] is the whole decision and takes no winit event,
//! so the behaviour is testable without a window; [`map_key`] is the thin
//! adapter from a real [`KeyEvent`] to it.
//!
//! Modifier state is explicit: every mapped key carries the mask that was held
//! at the time, so a host never has to infer Shift from a keysym. Caps and Num
//! are locks, not held keys, and winit's `ModifiersState` does not carry them;
//! [`ModifierState::note_key`] toggles them from the lock keys' own press, and
//! [`ModifierState::reset`] clears everything when focus or the lease is lost.

mod logical;
mod physical;

use winit::event::{ElementState, Ime, KeyEvent};
use winit::keyboard::{Key, KeyCode, ModifiersState, PhysicalKey};

use nesprotocol::v4::input::{
    INPUT_MODIFIER_ALT, INPUT_MODIFIER_CAPS, INPUT_MODIFIER_CTRL, INPUT_MODIFIER_LOGO,
    INPUT_MODIFIER_NUM, INPUT_MODIFIER_SHIFT, InputMode, KeyAction,
};

/// Which field of a key event the host should act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyMode {
    /// The client's XKB keysym: the key the client's layout labels.
    Logical,
    /// A USB HID usage: the key's physical position, layout-independent.
    Physical,
}

impl KeyMode {
    /// The mode's wire byte.
    pub fn input_mode(self) -> InputMode {
        match self {
            Self::Logical => InputMode::Logical,
            Self::Physical => InputMode::Physical,
        }
    }
}

/// One key event resolved for the wire.
///
/// Exactly one of `symbol` and `usage` is non-zero: the one `mode` names. The
/// other stays zero rather than being filled from the same event, because a
/// host that reads the wrong field would inject a different key than the client
/// pressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedKey {
    /// The field this key is expressed in.
    pub mode: KeyMode,
    /// XKB keysym in [`KeyMode::Logical`]; zero in physical mode.
    pub symbol: u32,
    /// USB HID usage in [`KeyMode::Physical`]; zero in logical mode.
    pub usage: u16,
    /// Shift/ctrl/alt/logo/caps/num, as the wire mask.
    pub modifiers: u16,
    /// Committed text, when this event produced any and it is a commit rather
    /// than the key's own label or an ordinary physical position.
    ///
    /// A commit is the event: the host injects the text instead of a key
    /// position, so an IME or dead-key result reaches the game even when there
    /// is no keysym for it. Physical mode carries text only when the event has
    /// no HID usage (a commit with no position); an ordinary physical letter
    /// never carries text, or it would become a tap instead of a held key. In
    /// logical mode text is carried only when it differs from the key's own
    /// character or the key has no resolvable keysym, so `A` and Enter stay
    /// keys rather than becoming text commits.
    pub text: Option<String>,
    /// What the key did, so a release and a repeat survive mapping. The host
    /// runs no second repeat clock, and a dropped release leaves a key down.
    pub action: KeyAction,
}

/// The modifier and lock state carried with every key.
///
/// Held modifiers come from winit's [`ModifiersState`]; Caps and Num are locks
/// and are tracked from the lock keys themselves. Everything is cleared
/// together by [`reset`](Self::reset), which is what focus loss and losing the
/// control lease call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModifierState {
    shift: bool,
    ctrl: bool,
    alt: bool,
    logo: bool,
    caps: bool,
    num: bool,
}

impl ModifierState {
    /// The wire mask for this state.
    pub fn modifiers(&self) -> u16 {
        let mut mask = 0;
        if self.shift {
            mask |= INPUT_MODIFIER_SHIFT;
        }
        if self.ctrl {
            mask |= INPUT_MODIFIER_CTRL;
        }
        if self.alt {
            mask |= INPUT_MODIFIER_ALT;
        }
        if self.logo {
            mask |= INPUT_MODIFIER_LOGO;
        }
        if self.caps {
            mask |= INPUT_MODIFIER_CAPS;
        }
        if self.num {
            mask |= INPUT_MODIFIER_NUM;
        }
        mask
    }

    /// Take the held modifiers from a `ModifiersChanged` event.
    ///
    /// Caps and Num are left alone: they are locks, and winit reports them
    /// nowhere in `ModifiersState`.
    pub fn set_modifiers(&mut self, state: ModifiersState) {
        self.shift = state.shift_key();
        self.ctrl = state.control_key();
        self.alt = state.alt_key();
        self.logo = state.super_key();
    }

    /// Set the lock state directly, for a client that can query it.
    pub fn set_locks(&mut self, caps: bool, num: bool) {
        self.caps = caps;
        self.num = num;
    }

    /// Note a key event before it is mapped.
    ///
    /// Only the two lock keys do anything. A lock toggles on a fresh press and
    /// not on its release or on an auto-repeat, which is why this takes the
    /// press state the pure [`map_parts`] signature deliberately omits.
    pub fn note_key(&mut self, physical: Option<PhysicalKey>, pressed: bool, repeat: bool) {
        if !pressed || repeat {
            return;
        }
        match physical {
            Some(PhysicalKey::Code(KeyCode::CapsLock)) => self.caps = !self.caps,
            Some(PhysicalKey::Code(KeyCode::NumLock)) => self.num = !self.num,
            _ => {}
        }
    }

    /// Forget every modifier and lock.
    ///
    /// Called when the window loses focus and when the control lease is lost:
    /// the releases for keys held at that moment go to a host that is no
    /// longer receiving this client's input, so carrying the modifiers forward
    /// would send the next key with state the game never saw pressed.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Resolve one key event for the wire, with no winit event required.
///
/// `mode` decides which field is authoritative, and the other is left zero.
/// `text` is the event's text, and is kept only when it is a real commit:
///
/// - Logical mode keeps it when it differs from the key's own character (a
///   dead key's composition, or an IME result) or when the key has no
///   resolvable keysym. An ordinary `A` or Enter is therefore a key, not a
///   commit.
/// - Physical mode keeps it only when the key has no HID usage: a commit with
///   no position. An ordinary physical `W` carries no text, so it stays a held
///   key and does not depend on the client's layout.
///
/// `action` is carried into [`MappedKey::action`] so down, up and repeat all
/// survive mapping. A key with neither a resolvable field nor a commit is
/// [`None`] — in physical mode that is an unmapped position, which is dropped
/// rather than guessed.
pub fn map_parts(
    mode: KeyMode,
    logical: Option<&Key>,
    physical: Option<PhysicalKey>,
    text: Option<&str>,
    action: KeyAction,
    state: &mut ModifierState,
) -> Option<MappedKey> {
    let text = text.filter(|text| !text.is_empty());

    let (symbol, usage) = match mode {
        KeyMode::Logical => (logical.and_then(logical::keysym).unwrap_or(0), 0),
        KeyMode::Physical => (0, physical.and_then(physical::usage).unwrap_or(0)),
    };

    let text = match mode {
        KeyMode::Logical => logical_commit(logical, symbol, text),
        KeyMode::Physical if usage == 0 => text,
        KeyMode::Physical => None,
    }
    .map(str::to_owned);

    // A text commit stands on its own only when there is no position to send:
    // the host injects the text, not a key.
    if symbol == 0 && usage == 0 && text.is_none() {
        return None;
    }

    // A release carries the mask the press was mapped under, minus the
    // modifier being released. X11 reports the pre-event modifier state, so a
    // Shift up still says Shift is held; sending that mask would make the host
    // re-press Shift to match it before injecting the release.
    let modifiers = match released_modifier_bit(physical, logical) {
        Some(bit) if action == KeyAction::Up => state.modifiers() & !bit,
        _ => state.modifiers(),
    };

    Some(MappedKey {
        mode,
        symbol,
        usage,
        modifiers,
        text,
        action,
    })
}

/// The wire mask bit for a modifier key's own release, if this event is one.
///
/// The physical code is checked first because it survives a layout that labels
/// the key differently; the logical name is the fallback for events without a
/// code. Caps and Num are locks, not held modifiers, and are not here.
fn released_modifier_bit(physical: Option<PhysicalKey>, logical: Option<&Key>) -> Option<u16> {
    if let Some(PhysicalKey::Code(code)) = physical {
        return match code {
            KeyCode::ShiftLeft | KeyCode::ShiftRight => Some(INPUT_MODIFIER_SHIFT),
            KeyCode::ControlLeft | KeyCode::ControlRight => Some(INPUT_MODIFIER_CTRL),
            KeyCode::AltLeft | KeyCode::AltRight => Some(INPUT_MODIFIER_ALT),
            KeyCode::SuperLeft | KeyCode::SuperRight => Some(INPUT_MODIFIER_LOGO),
            _ => None,
        };
    }
    match logical {
        Some(Key::Named(winit::keyboard::NamedKey::Shift)) => Some(INPUT_MODIFIER_SHIFT),
        Some(Key::Named(winit::keyboard::NamedKey::Control)) => Some(INPUT_MODIFIER_CTRL),
        Some(Key::Named(winit::keyboard::NamedKey::Alt | winit::keyboard::NamedKey::AltGraph)) => {
            Some(INPUT_MODIFIER_ALT)
        }
        Some(Key::Named(winit::keyboard::NamedKey::Super | winit::keyboard::NamedKey::Meta)) => {
            Some(INPUT_MODIFIER_LOGO)
        }
        _ => None,
    }
}

/// Whether a logical event's text is a commit rather than the key's own label.
///
/// A key with no keysym (dead, unidentified) can only be expressed by its text,
/// so that text is the commit. A character key whose text is its own character
/// is an ordinary press. Named keys with a keysym (`Enter`, `Tab`, arrows) have
/// no own character and never commit their textual equivalent.
fn logical_commit<'a>(
    logical: Option<&Key>,
    symbol: u32,
    text: Option<&'a str>,
) -> Option<&'a str> {
    let text = text?;
    if symbol == 0 {
        return Some(text);
    }
    match logical.and_then(logical::own_text) {
        Some(own) if own != text => Some(text),
        _ => None,
    }
}

/// Adapt a real key event and resolve it for the wire.
///
/// The lock keys are noted first so the event that toggles Caps or Num already
/// carries the new lock bit. Everything else is [`map_parts`].
pub fn map_key(event: &KeyEvent, mode: KeyMode, state: &mut ModifierState) -> Option<MappedKey> {
    let pressed = event.state == ElementState::Pressed;
    state.note_key(Some(event.physical_key), pressed, event.repeat);

    let action = if !pressed {
        KeyAction::Up
    } else if event.repeat {
        KeyAction::Repeat
    } else {
        KeyAction::Down
    };

    map_parts(
        mode,
        Some(&event.logical_key),
        Some(event.physical_key),
        event.text.as_deref(),
        action,
        state,
    )
}

/// The text an IME event commits, if it commits any.
///
/// `Commit` is text and is the only variant that reaches the game. `Preedit`
/// is deliberately never sent: it is the composition still being edited, and a
/// host that injected it would type characters the person has not accepted.
/// The remaining variants are state changes with no text of their own.
pub fn map_ime(event: &Ime) -> Option<String> {
    match event {
        Ime::Commit(text) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::keyboard::{NamedKey, NativeKey, NativeKeyCode};

    fn character(text: &str) -> Key {
        Key::Character(text.into())
    }

    #[test]
    fn a_logical_key_uses_the_clients_keysym_not_its_scancode() {
        let mut state = ModifierState::default();
        let key = character("a");

        let mapped = map_parts(
            KeyMode::Logical,
            Some(&key),
            Some(PhysicalKey::Code(KeyCode::KeyA)),
            Some("a"),
            KeyAction::Down,
            &mut state,
        )
        .expect("a character key is mapped");

        assert_eq!(mapped.mode, KeyMode::Logical);
        assert_eq!(mapped.symbol, 'a' as u32);
        assert_eq!(mapped.usage, 0, "logical mode carries no HID usage");
        assert_eq!(mapped.text, None, "the key's own character is not a commit");
        assert_eq!(mapped.action, KeyAction::Down);
    }

    #[test]
    fn a_logical_key_uses_a_unicode_keysym_outside_latin1() {
        let mut state = ModifierState::default();
        let key = character("日");

        let mapped = map_parts(
            KeyMode::Logical,
            Some(&key),
            Some(PhysicalKey::Code(KeyCode::KeyE)),
            Some("日"),
            KeyAction::Down,
            &mut state,
        )
        .expect("a character with no legacy keysym is mapped");

        assert_eq!(
            mapped.symbol, 0x0100_65e5,
            "Unicode keysym, not the bare code point"
        );
    }

    #[test]
    fn a_logical_named_key_uses_its_keysym() {
        let mut state = ModifierState::default();
        let up = Key::Named(NamedKey::ArrowUp);

        let mapped = map_parts(
            KeyMode::Logical,
            Some(&up),
            Some(PhysicalKey::Code(KeyCode::ArrowUp)),
            None,
            KeyAction::Down,
            &mut state,
        )
        .expect("an arrow key is mapped");

        assert_eq!(mapped.symbol, 0xff52, "XKB Up");
    }

    #[test]
    fn a_physical_key_uses_the_hid_usage() {
        let mut state = ModifierState::default();
        let key = character("a");

        let mapped = map_parts(
            KeyMode::Physical,
            Some(&key),
            Some(PhysicalKey::Code(KeyCode::KeyA)),
            None,
            KeyAction::Down,
            &mut state,
        )
        .expect("a physical key is mapped");

        assert_eq!(mapped.mode, KeyMode::Physical);
        assert_eq!(mapped.usage, 0x04, "USB HID usage Keyboard A");
        assert_eq!(mapped.symbol, 0, "physical mode carries no keysym");

        let up = Key::Named(NamedKey::ArrowUp);
        let mapped = map_parts(
            KeyMode::Physical,
            Some(&up),
            Some(PhysicalKey::Code(KeyCode::ArrowUp)),
            None,
            KeyAction::Down,
            &mut state,
        )
        .expect("a physical arrow key is mapped");
        assert_eq!(mapped.usage, 0x52, "USB HID usage Keyboard Up Arrow");

        // The two extra positions nescope maps; without them a European
        // keyboard's key or the keypad's equals is silently dropped.
        assert_eq!(
            physical::usage(PhysicalKey::Code(KeyCode::IntlBackslash)),
            Some(0x64)
        );
        assert_eq!(
            physical::usage(PhysicalKey::Code(KeyCode::NumpadEqual)),
            Some(0x67)
        );
    }

    #[test]
    fn modifiers_are_explicit_and_reset_on_focus_loss() {
        let mut state = ModifierState::default();
        state.set_modifiers(
            ModifiersState::SHIFT
                | ModifiersState::CONTROL
                | ModifiersState::ALT
                | ModifiersState::SUPER,
        );
        assert_eq!(
            state.modifiers(),
            INPUT_MODIFIER_SHIFT | INPUT_MODIFIER_CTRL | INPUT_MODIFIER_ALT | INPUT_MODIFIER_LOGO
        );

        state.note_key(Some(PhysicalKey::Code(KeyCode::CapsLock)), true, false);
        state.note_key(Some(PhysicalKey::Code(KeyCode::CapsLock)), false, false);
        state.note_key(Some(PhysicalKey::Code(KeyCode::NumLock)), true, false);
        assert_eq!(
            state.modifiers(),
            INPUT_MODIFIER_SHIFT
                | INPUT_MODIFIER_CTRL
                | INPUT_MODIFIER_ALT
                | INPUT_MODIFIER_LOGO
                | INPUT_MODIFIER_CAPS
                | INPUT_MODIFIER_NUM,
            "a lock toggles once on press and not again on release"
        );

        let key = character("A");
        let mapped = map_parts(
            KeyMode::Logical,
            Some(&key),
            Some(PhysicalKey::Code(KeyCode::KeyA)),
            Some("A"),
            KeyAction::Down,
            &mut state,
        )
        .expect("a shifted key is mapped");
        assert_eq!(mapped.modifiers, state.modifiers());

        state.reset();
        assert_eq!(state.modifiers(), 0, "focus loss clears every bit");
    }

    #[test]
    fn a_modifier_release_does_not_carry_its_own_bit() {
        // X11 reports the modifier state before the release, so the up event for
        // Shift still says Shift is held. The mask must not: the host would
        // reconcile to it by pressing Shift before injecting the release.
        let mut state = ModifierState::default();
        state.set_modifiers(ModifiersState::SHIFT | ModifiersState::CONTROL);

        let shift = Key::Named(NamedKey::Shift);
        let mapped = map_parts(
            KeyMode::Logical,
            Some(&shift),
            Some(PhysicalKey::Code(KeyCode::ShiftLeft)),
            None,
            KeyAction::Up,
            &mut state,
        )
        .expect("a shift release maps");
        assert_eq!(
            mapped.modifiers & INPUT_MODIFIER_SHIFT,
            0,
            "the released Shift bit is cleared"
        );
        assert_ne!(
            mapped.modifiers & INPUT_MODIFIER_CTRL,
            0,
            "the modifier that is still held stays in the mask"
        );

        let control = Key::Named(NamedKey::Control);
        let mapped = map_parts(
            KeyMode::Logical,
            Some(&control),
            Some(PhysicalKey::Code(KeyCode::ControlRight)),
            None,
            KeyAction::Up,
            &mut state,
        )
        .expect("a control release maps");
        assert_eq!(
            mapped.modifiers & INPUT_MODIFIER_CTRL,
            0,
            "the released Control bit is cleared"
        );
        assert_ne!(
            mapped.modifiers & INPUT_MODIFIER_SHIFT,
            0,
            "unrelated held modifiers are untouched"
        );

        // A press still carries the state as winit reported it. Only the key
        // that is being released loses its own bit.
        let mapped = map_parts(
            KeyMode::Logical,
            Some(&shift),
            Some(PhysicalKey::Code(KeyCode::ShiftLeft)),
            None,
            KeyAction::Down,
            &mut state,
        )
        .expect("a shift press maps");
        assert_ne!(
            mapped.modifiers & INPUT_MODIFIER_SHIFT,
            0,
            "a press is not stripped of its modifier"
        );
    }

    #[test]
    fn an_ime_commit_becomes_text_not_key_events() {
        assert_eq!(
            map_ime(&Ime::Commit("日本".into())),
            Some("日本".to_string())
        );
        assert_eq!(
            map_ime(&Ime::Preedit("に".into(), Some((0, 1)))),
            None,
            "a preedit is not committed text"
        );
        assert_eq!(map_ime(&Ime::Commit(String::new())), None);
    }

    #[test]
    fn a_dead_key_without_a_commit_emits_nothing() {
        let mut state = ModifierState::default();
        let dead = Key::Dead(Some('´'));
        let unmapped = map_parts(
            KeyMode::Logical,
            Some(&dead),
            Some(PhysicalKey::Code(KeyCode::Quote)),
            None,
            KeyAction::Down,
            &mut state,
        );
        assert!(unmapped.is_none(), "a dead key alone commits nothing");

        let dead = Key::Dead(None);
        let unmapped = map_parts(
            KeyMode::Logical,
            Some(&dead),
            Some(PhysicalKey::Code(KeyCode::Quote)),
            None,
            KeyAction::Down,
            &mut state,
        );
        assert!(unmapped.is_none());
    }

    #[test]
    fn an_unmapped_physical_key_is_not_guessed() {
        let mut state = ModifierState::default();
        let key = Key::Named(NamedKey::F25);

        assert!(
            map_parts(
                KeyMode::Physical,
                Some(&key),
                Some(PhysicalKey::Code(KeyCode::F25)),
                None,
                KeyAction::Down,
                &mut state,
            )
            .is_none(),
            "a key with no HID usage is dropped, not guessed"
        );
    }

    #[test]
    fn a_logical_letter_is_not_a_text_commit() {
        let mut state = ModifierState::default();
        let a = character("A");

        let mapped = map_parts(
            KeyMode::Logical,
            Some(&a),
            Some(PhysicalKey::Code(KeyCode::KeyA)),
            Some("A"),
            KeyAction::Down,
            &mut state,
        )
        .expect("a shifted letter is mapped");

        assert_eq!(mapped.symbol, 'A' as u32);
        assert_eq!(mapped.text, None, "an ordinary letter stays a key");

        let enter = Key::Named(NamedKey::Enter);
        let mapped = map_parts(
            KeyMode::Logical,
            Some(&enter),
            Some(PhysicalKey::Code(KeyCode::Enter)),
            Some("\r"),
            KeyAction::Down,
            &mut state,
        )
        .expect("Enter is mapped");

        assert_eq!(mapped.symbol, 0xff0d);
        assert_eq!(
            mapped.text, None,
            "Enter's textual equivalent is the key, not a commit"
        );
    }

    #[test]
    fn a_logical_composition_is_a_text_commit() {
        let mut state = ModifierState::default();
        let key = character("e");

        let mapped = map_parts(
            KeyMode::Logical,
            Some(&key),
            Some(PhysicalKey::Code(KeyCode::KeyE)),
            Some("é"),
            KeyAction::Down,
            &mut state,
        )
        .expect("a composed character is mapped");

        assert_eq!(mapped.symbol, 'e' as u32);
        assert_eq!(
            mapped.text.as_deref(),
            Some("é"),
            "text that differs from the key's own character is a commit"
        );
    }

    #[test]
    fn a_physical_letter_is_not_a_text_commit() {
        let mut state = ModifierState::default();
        let w = character("w");

        let mapped = map_parts(
            KeyMode::Physical,
            Some(&w),
            Some(PhysicalKey::Code(KeyCode::KeyW)),
            Some("w"),
            KeyAction::Down,
            &mut state,
        )
        .expect("a physical letter is mapped");

        assert_eq!(mapped.usage, 0x1a, "USB HID usage Keyboard W");
        assert_eq!(
            mapped.text, None,
            "a physical letter must stay a held key, not become a tap"
        );

        // A commit with no position still survives: there is nothing to hold.
        let unidentified = Key::Unidentified(NativeKey::Unidentified);
        let mapped = map_parts(
            KeyMode::Physical,
            Some(&unidentified),
            Some(PhysicalKey::Unidentified(NativeKeyCode::Unidentified)),
            Some("日"),
            KeyAction::Down,
            &mut state,
        )
        .expect("a commit with no position is text");

        assert_eq!(mapped.usage, 0);
        assert_eq!(mapped.text.as_deref(), Some("日"));
    }

    #[test]
    fn a_logical_unidentified_key_does_not_fall_back_to_its_position() {
        let mut state = ModifierState::default();
        let key = Key::Unidentified(NativeKey::Unidentified);

        assert!(
            map_parts(
                KeyMode::Logical,
                Some(&key),
                Some(PhysicalKey::Code(KeyCode::KeyA)),
                None,
                KeyAction::Down,
                &mut state,
            )
            .is_none(),
            "logical mode must not guess from the HID position"
        );
    }

    #[test]
    fn an_action_survives_mapping() {
        let mut state = ModifierState::default();
        let key = character("a");

        let mapped = map_parts(
            KeyMode::Logical,
            Some(&key),
            Some(PhysicalKey::Code(KeyCode::KeyA)),
            None,
            KeyAction::Up,
            &mut state,
        )
        .expect("a release is mapped");
        assert_eq!(mapped.action, KeyAction::Up);

        let mapped = map_parts(
            KeyMode::Logical,
            Some(&key),
            Some(PhysicalKey::Code(KeyCode::KeyA)),
            None,
            KeyAction::Repeat,
            &mut state,
        )
        .expect("a repeat is mapped");
        assert_eq!(mapped.action, KeyAction::Repeat);
    }
}
