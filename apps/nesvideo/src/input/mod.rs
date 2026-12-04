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
    INPUT_MODIFIER_NUM, INPUT_MODIFIER_SHIFT, InputMode,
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
    /// Committed text, when this event produced any.
    ///
    /// A commit is the event in either mode: the host injects the text rather
    /// than a key position, so an IME or dead-key result reaches the game even
    /// when there is no keysym for it.
    pub text: Option<String>,
    /// Whether the client's repeat timer produced this event. The host runs no
    /// second repeat clock, so this must survive mapping.
    pub repeat: bool,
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
/// `text` is the event's committed text, carried through as-is: it is what
/// makes an IME composition or a dead-key result reach the host even when the
/// key itself has no keysym. A key with neither a resolvable field nor text is
/// [`None`] — in physical mode that is an unmapped position, which is dropped
/// rather than guessed.
///
/// `repeat` says the client's repeat timer fired; it is carried into
/// [`MappedKey::repeat`] so the host can distinguish a held key from a fresh
/// press.
pub fn map_parts(
    mode: KeyMode,
    logical: Option<&Key>,
    physical: Option<PhysicalKey>,
    text: Option<&str>,
    repeat: bool,
    state: &mut ModifierState,
) -> Option<MappedKey> {
    let text = text.filter(|text| !text.is_empty()).map(str::to_owned);

    let (symbol, usage) = match mode {
        KeyMode::Logical => (logical.and_then(logical::keysym).unwrap_or(0), 0),
        KeyMode::Physical => (0, physical.and_then(physical::usage).unwrap_or(0)),
    };

    // A text commit stands on its own: the host injects the text, not the key
    // position, so a composed character survives a key that has no keysym.
    if symbol == 0 && usage == 0 && text.is_none() {
        return None;
    }

    Some(MappedKey {
        mode,
        symbol,
        usage,
        modifiers: state.modifiers(),
        text,
        repeat,
    })
}

/// Adapt a real key event and resolve it for the wire.
///
/// The lock keys are noted first so the event that toggles Caps or Num already
/// carries the new lock bit. Everything else is [`map_parts`].
pub fn map_key(event: &KeyEvent, mode: KeyMode, state: &mut ModifierState) -> Option<MappedKey> {
    state.note_key(
        Some(event.physical_key),
        event.state == ElementState::Pressed,
        event.repeat,
    );
    map_parts(
        mode,
        Some(&event.logical_key),
        Some(event.physical_key),
        event.text.as_deref(),
        event.repeat,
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
    use winit::keyboard::NamedKey;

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
            false,
            &mut state,
        )
        .expect("a character key is mapped");

        assert_eq!(mapped.mode, KeyMode::Logical);
        assert_eq!(mapped.symbol, 'a' as u32);
        assert_eq!(mapped.usage, 0, "logical mode carries no HID usage");
        assert_eq!(mapped.text.as_deref(), Some("a"));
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
            false,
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
            false,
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
            false,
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
            false,
            &mut state,
        )
        .expect("a physical arrow key is mapped");
        assert_eq!(mapped.usage, 0x52, "USB HID usage Keyboard Up Arrow");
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
            false,
            &mut state,
        )
        .expect("a shifted key is mapped");
        assert_eq!(mapped.modifiers, state.modifiers());

        state.reset();
        assert_eq!(state.modifiers(), 0, "focus loss clears every bit");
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
            false,
            &mut state,
        );
        assert!(unmapped.is_none(), "a dead key alone commits nothing");

        let dead = Key::Dead(None);
        let unmapped = map_parts(
            KeyMode::Logical,
            Some(&dead),
            Some(PhysicalKey::Code(KeyCode::Quote)),
            None,
            false,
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
                false,
                &mut state,
            )
            .is_none(),
            "a key with no HID usage is dropped, not guessed"
        );
    }
}
