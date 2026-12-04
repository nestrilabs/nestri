//! Logical keys: the character or named action the client's layout labels.
//!
//! winit's `logical_key` is already translated through the client's own layout,
//! so this module only has to give it the numeric XKB keysym the wire carries.
//! A character gets the keysym for its code point: Latin-1 and the characters
//! with legacy keysyms map to those (`é` is `0xe9`), and everything else uses
//! the Unicode keysym `0x01000000 | code point` (`日` is `0x010065e5`), so the
//! host can map it onto its own layout. A named key gets the XKB constant
//! (`Return`, `Up`, `Shift_L`, ...). Anything that is not a key that can be
//! pressed on its own — a dead key before composition, an unidentified native
//! key — has no keysym and is [`None`]; the committed text arrives through the
//! event's `text` field instead.

use winit::keyboard::{Key, NamedKey};
use xkbcommon::xkb;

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

/// The Unicode keysym for one character.
///
/// `utf32_to_keysym` returns `NoSymbol` for a code point XKB cannot encode
/// (noncharacters and the planes outside Unicode), which is refused rather
/// than sent as zero.
fn unicode_keysym(character: char) -> Option<u32> {
    let raw = xkb::utf32_to_keysym(character as u32).raw();
    (raw != 0).then_some(raw)
}

/// The XKB keysym for a named key.
///
/// Left-hand modifiers are used for the side-less `NamedKey` variants: the
/// wire carries no location, and a modifier's side changes nothing a game can
/// observe beyond which key the host holds. Keys with no XKB equivalent
/// (`Fn`, media keys, the IME-only names) fall back to their text or are
/// dropped.
fn named_keysym(key: NamedKey) -> Option<u32> {
    // XKB keysym constants, with the names they carry in keysymdef.h.
    const BACKSPACE: u32 = 0xff08;
    const TAB: u32 = 0xff09;
    const CLEAR: u32 = 0xff0b;
    const RETURN: u32 = 0xff0d;
    const PAUSE: u32 = 0xff13;
    const SCROLL_LOCK: u32 = 0xff14;
    const ESCAPE: u32 = 0xff1b;
    const HOME: u32 = 0xff50;
    const LEFT: u32 = 0xff51;
    const UP: u32 = 0xff52;
    const RIGHT: u32 = 0xff53;
    const DOWN: u32 = 0xff54;
    const PAGE_UP: u32 = 0xff55;
    const PAGE_DOWN: u32 = 0xff56;
    const END: u32 = 0xff57;
    const PRINT: u32 = 0xff61;
    const INSERT: u32 = 0xff63;
    const MENU: u32 = 0xff67;
    const NUM_LOCK: u32 = 0xff7f;
    const F1: u32 = 0xffbe;
    const F12: u32 = 0xffc9;
    const F13: u32 = 0xffca;
    const F24: u32 = 0xffd5;
    const SHIFT_L: u32 = 0xffe1;
    const CONTROL_L: u32 = 0xffe3;
    const CAPS_LOCK: u32 = 0xffe5;
    const META_L: u32 = 0xffe7;
    const ALT_L: u32 = 0xffe9;
    const SUPER_L: u32 = 0xffeb;
    const HYPER_L: u32 = 0xffed;
    const DELETE: u32 = 0xffff;
    const ISO_LEVEL3_SHIFT: u32 = 0xfe03;

    Some(match key {
        NamedKey::Enter => RETURN,
        NamedKey::Tab => TAB,
        NamedKey::Space => 0x20,
        NamedKey::Backspace => BACKSPACE,
        NamedKey::Escape => ESCAPE,
        NamedKey::Delete => DELETE,
        NamedKey::Insert => INSERT,
        NamedKey::Home => HOME,
        NamedKey::End => END,
        NamedKey::PageUp => PAGE_UP,
        NamedKey::PageDown => PAGE_DOWN,
        NamedKey::ArrowLeft => LEFT,
        NamedKey::ArrowUp => UP,
        NamedKey::ArrowRight => RIGHT,
        NamedKey::ArrowDown => DOWN,
        NamedKey::Shift => SHIFT_L,
        NamedKey::Control => CONTROL_L,
        NamedKey::Alt => ALT_L,
        NamedKey::AltGraph => ISO_LEVEL3_SHIFT,
        NamedKey::Super => SUPER_L,
        NamedKey::Meta => META_L,
        NamedKey::Hyper => HYPER_L,
        NamedKey::CapsLock => CAPS_LOCK,
        NamedKey::NumLock => NUM_LOCK,
        NamedKey::ScrollLock => SCROLL_LOCK,
        NamedKey::PrintScreen => PRINT,
        NamedKey::Pause => PAUSE,
        NamedKey::Clear => CLEAR,
        NamedKey::ContextMenu => MENU,
        NamedKey::F1 => F1,
        NamedKey::F2 => F1 + 1,
        NamedKey::F3 => F1 + 2,
        NamedKey::F4 => F1 + 3,
        NamedKey::F5 => F1 + 4,
        NamedKey::F6 => F1 + 5,
        NamedKey::F7 => F1 + 6,
        NamedKey::F8 => F1 + 7,
        NamedKey::F9 => F1 + 8,
        NamedKey::F10 => F1 + 9,
        NamedKey::F11 => F1 + 10,
        NamedKey::F12 => F12,
        NamedKey::F13 => F13,
        NamedKey::F14 => F13 + 1,
        NamedKey::F15 => F13 + 2,
        NamedKey::F16 => F13 + 3,
        NamedKey::F17 => F13 + 4,
        NamedKey::F18 => F13 + 5,
        NamedKey::F19 => F13 + 6,
        NamedKey::F20 => F13 + 7,
        NamedKey::F21 => F13 + 8,
        NamedKey::F22 => F13 + 9,
        NamedKey::F23 => F13 + 10,
        NamedKey::F24 => F24,
        _ => return None,
    })
}
