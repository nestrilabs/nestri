//! Logical keys: the character or named action the client's layout labels.
//!
//! winit's `logical_key` is already translated through the client's own layout,
//! so this module only has to give it the numeric XKB keysym the wire carries.
//! `xkeysym` is pure Rust: the client links no system libxkbcommon, so it
//! builds on macOS and Windows as well as Linux.
//!
//! A character gets the keysym for its code point: Latin-1 and the characters
//! with legacy keysyms map to those (`é` is `0xe9`), and everything else uses
//! the Unicode keysym `0x01000000 | code point` (`日` is `0x010065e5`), so the
//! host can map it onto its own layout. A named key gets the XKB constant
//! (`Return`, `Up`, `Shift_L`, ...). Anything that is not a key that can be
//! pressed on its own — a dead key before composition, an unidentified native
//! key — has no keysym and is [`None`]; the committed text arrives through the
//! event's `text` field instead.

use winit::keyboard::{Key, NamedKey};
use xkeysym::{Keysym, key};

/// The XKB keysym a logical key names, or `None` when it names no key.
pub fn keysym(key: &Key) -> Option<u32> {
    match key {
        Key::Character(text) => text.chars().next().and_then(unicode_keysym),
        Key::Named(named) => named_keysym(*named).or_else(|| {
            // A named key with a textual equivalent but no explicit entry here
            // (a platform's extra key) still has a keysym through its
            // character, if it has one.
            named
                .to_text()
                .and_then(|text| text.chars().next())
                .and_then(unicode_keysym)
        }),
        Key::Dead(_) | Key::Unidentified(_) => None,
    }
}

/// The text a logical key types by itself.
///
/// `Some` only for `Key::Character`: that string is what the key means, so an
/// event whose `text` equals it is an ordinary press, not a commit. Named keys
/// have no such string; their `text` (Enter's `"\r"`, Space's `" "`) is the
/// key's own representation and must not become a commit either.
pub fn own_text(key: &Key) -> Option<&str> {
    match key {
        Key::Character(text) => Some(text),
        _ => None,
    }
}

/// The keysym for one character, or `None` for a code point XKB cannot name.
fn unicode_keysym(character: char) -> Option<u32> {
    let keysym = Keysym::from_char(character);
    (keysym != Keysym::NoSymbol).then(|| keysym.raw())
}

/// The XKB keysym for a named key.
///
/// Left-hand modifiers are used for the side-less `NamedKey` variants: the
/// wire carries no location, and a modifier's side changes nothing a game can
/// observe beyond which key the host holds. Keys with no XKB equivalent
/// (`Fn`, media keys, the IME-only names) fall back to their text or are
/// dropped.
fn named_keysym(key: NamedKey) -> Option<u32> {
    Some(match key {
        NamedKey::Enter => key::Return,
        NamedKey::Tab => key::Tab,
        NamedKey::Space => key::space,
        NamedKey::Backspace => key::BackSpace,
        NamedKey::Escape => key::Escape,
        NamedKey::Delete => key::Delete,
        NamedKey::Insert => key::Insert,
        NamedKey::Home => key::Home,
        NamedKey::End => key::End,
        NamedKey::PageUp => key::Prior,
        NamedKey::PageDown => key::Next,
        NamedKey::ArrowLeft => key::Left,
        NamedKey::ArrowUp => key::Up,
        NamedKey::ArrowRight => key::Right,
        NamedKey::ArrowDown => key::Down,
        NamedKey::Shift => key::Shift_L,
        NamedKey::Control => key::Control_L,
        NamedKey::Alt => key::Alt_L,
        NamedKey::AltGraph => key::ISO_Level3_Shift,
        NamedKey::Super => key::Super_L,
        NamedKey::Meta => key::Meta_L,
        NamedKey::Hyper => key::Hyper_L,
        NamedKey::CapsLock => key::Caps_Lock,
        NamedKey::NumLock => key::Num_Lock,
        NamedKey::ScrollLock => key::Scroll_Lock,
        NamedKey::PrintScreen => key::Print,
        NamedKey::Pause => key::Pause,
        NamedKey::Clear => key::Clear,
        NamedKey::ContextMenu => key::Menu,
        NamedKey::F1 => key::F1,
        NamedKey::F2 => key::F1 + 1,
        NamedKey::F3 => key::F1 + 2,
        NamedKey::F4 => key::F1 + 3,
        NamedKey::F5 => key::F1 + 4,
        NamedKey::F6 => key::F1 + 5,
        NamedKey::F7 => key::F1 + 6,
        NamedKey::F8 => key::F1 + 7,
        NamedKey::F9 => key::F1 + 8,
        NamedKey::F10 => key::F1 + 9,
        NamedKey::F11 => key::F1 + 10,
        NamedKey::F12 => key::F12,
        NamedKey::F13 => key::F13,
        NamedKey::F14 => key::F13 + 1,
        NamedKey::F15 => key::F13 + 2,
        NamedKey::F16 => key::F13 + 3,
        NamedKey::F17 => key::F13 + 4,
        NamedKey::F18 => key::F13 + 5,
        NamedKey::F19 => key::F13 + 6,
        NamedKey::F20 => key::F13 + 7,
        NamedKey::F21 => key::F13 + 8,
        NamedKey::F22 => key::F13 + 9,
        NamedKey::F23 => key::F13 + 10,
        NamedKey::F24 => key::F24,
        _ => return None,
    })
}
