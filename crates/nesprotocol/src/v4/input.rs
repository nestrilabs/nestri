//! Input and control-lease messages.
//!
//! A v4 client is a viewer until it is granted a lease on one host window, so
//! the keyboard and pointer stay a shared resource: one seat, one controller
//! per window. The messages here are that conversation —
//! [`InputHello`](super::control::ControlMessage::InputHello) says how a
//! connection will send keys, the `Control*` family asks for, relays, decides,
//! grants and releases a lease, and `KeyInput`/`PointerInput` carry the input
//! itself. [`InputRejected`](super::control::ControlMessage::InputRejected) is
//! the host's answer to input it will not apply.
//!
//! # Keys
//!
//! A key names its [`InputMode`]. In [`InputMode::Logical`] the symbol is the
//! client's XKB keysym and `text` may carry an IME or dead-key commit; the host
//! injects the symbol or the text, so a labelled key follows the client's
//! layout. In [`InputMode::Physical`] the usage is a USB HID usage and the host
//! injects that physical position, so WASD stays where it is on every layout.
//! Both modes carry the same explicit modifier bitmask; neither field is
//! guessed from the other.
//!
//! # Pointer
//!
//! Pointer coordinates are **fixed point millionths** of the window's width and
//! height, in `0..=`[`POINTER_COORDINATE_MAX`], not floats. `ControlMessage` is
//! `Eq`, and a float coordinate is not: two decoders would have to agree on a
//! bit pattern to compare a message, and a NaN could never be compared at all.
//! A value above the maximum is refused rather than clamped — a position
//! outside the window is a sender bug, not a cursor at the edge. `amount` is
//! thousandths of a scroll step, signed, so the axis and direction survive
//! without a second field.
//!
//! # Releases
//!
//! A release is a `KeyInput` or `PointerInput` with an up action, or a
//! `ControlReleased`. All three travel on the reliable control stream and are
//! never coalesced: a dropped release leaves a key down on the host. Motion may
//! be coalesced; it may never overtake a release.

use super::ids::WindowId;

/// The largest normalized pointer coordinate: one millionth of the window.
///
/// A coordinate is in `0..=POINTER_COORDINATE_MAX` along each axis, so the
/// bottom-right corner is exactly `(1_000_000, 1_000_000)`. The scale is fixed
/// on the wire because the message type is `Eq`; a float would not be.
pub const POINTER_COORDINATE_MAX: u32 = 1_000_000;

/// How a connection encodes keys.
///
/// Negotiated once in [`ControlMessage::InputHello`](super::control::ControlMessage::InputHello)
/// and repeated in every key message, so a mis-set mode is visible per event
/// rather than only at the handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputMode {
    /// XKB keysym plus committed text: the key the client's layout labels.
    Logical,
    /// USB HID usage: the physical key position, independent of layout.
    Physical,
}

impl InputMode {
    /// The mode's wire byte: 0 logical, 1 physical.
    pub const fn to_byte(self) -> u8 {
        match self {
            Self::Logical => 0,
            Self::Physical => 1,
        }
    }

    /// The mode a byte names, or `None` for a byte this build does not define.
    ///
    /// An unknown mode is refused rather than read as logical: the two modes
    /// carry different fields and guessing would inject the wrong key.
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Logical),
            1 => Some(Self::Physical),
            _ => None,
        }
    }
}

/// What a key did.
///
/// Repeats are the client's: its keyboard settings decide the cadence, and the
/// host runs no second repeat clock. The three actions are distinct on the wire
/// so a host can tell a held key's repeat from a fresh press.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyAction {
    /// The key went down.
    Down,
    /// The key came up. Reliable and never coalesced.
    Up,
    /// The key is still down and the client's repeat timer fired.
    Repeat,
}

impl KeyAction {
    /// The action's wire byte: 0 down, 1 up, 2 repeat.
    pub const fn to_byte(self) -> u8 {
        match self {
            Self::Down => 0,
            Self::Up => 1,
            Self::Repeat => 2,
        }
    }

    /// The action a byte names, or `None` for a byte this build does not
    /// define.
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Down),
            1 => Some(Self::Up),
            2 => Some(Self::Repeat),
            _ => None,
        }
    }
}

/// One keyboard event, targeted at a window.
///
/// `symbol` and `usage` are both carried in either mode: `symbol` is the XKB
/// keysym a logical sender resolved, `usage` the USB HID usage a physical
/// sender read, and the field the mode does not use is zero. Both travel so a
/// message round-trips field for field; `text` is absent when the key commits
/// nothing, which is most keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInput {
    /// The host window the key is for. Never zero.
    pub window: WindowId,
    /// Which encoding `symbol` and `usage` are in.
    pub mode: InputMode,
    /// Down, up or repeat.
    pub action: KeyAction,
    /// XKB keysym in [`InputMode::Logical`]; zero when there is none.
    pub symbol: u32,
    /// USB HID usage in [`InputMode::Physical`]; zero when there is none.
    pub usage: u16,
    /// The modifier bitmask at the time of the event: shift, ctrl, alt, logo,
    /// caps and num.
    pub modifiers: u16,
    /// Committed text from an IME or dead key, as UTF-8. Absent for a key that
    /// commits nothing; never a fabricated key sequence.
    pub text: Option<String>,
}

/// What a pointer event did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PointerKind {
    /// The pointer moved. Coalescible to the latest position.
    Motion,
    /// A button went down. Claims the drag until every button is up.
    ButtonDown,
    /// A button came up. Reliable and never coalesced.
    ButtonUp,
    /// A vertical scroll step; `amount` is positive up, negative down.
    ScrollVertical,
    /// A horizontal scroll step; `amount` is positive right, negative left.
    ScrollHorizontal,
}

impl PointerKind {
    /// The kind's wire byte: 0 motion, 1 button down, 2 button up, 3 vertical
    /// scroll, 4 horizontal scroll.
    pub const fn to_byte(self) -> u8 {
        match self {
            Self::Motion => 0,
            Self::ButtonDown => 1,
            Self::ButtonUp => 2,
            Self::ScrollVertical => 3,
            Self::ScrollHorizontal => 4,
        }
    }

    /// The kind a byte names, or `None` for a byte this build does not define.
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Motion),
            1 => Some(Self::ButtonDown),
            2 => Some(Self::ButtonUp),
            3 => Some(Self::ScrollVertical),
            4 => Some(Self::ScrollHorizontal),
            _ => None,
        }
    }
}

/// One connection's pointer position on one window, for remote-cursor display.
///
/// This is **presence**, not input: a viewer sends it for a window it has
/// selected even while it holds no lease, and the host relays it to the other
/// viewers of that window without applying it to any seat. `x` and `y` are
/// millionths of the window's width and height, the same fixed point as
/// [`PointerInput`], so the message stays `Eq` and every client scales it to
/// its own picture.
///
/// A client writes `connection` as 0: it does not know the host's name for
/// it. The host replaces it with the real connection id before relaying, and
/// a client never sees its own presence.
///
/// `buttons` is a bitmask of held pointer buttons, bit N for button N. Bit 7
/// ([`CURSOR_PRESENCE_REMOVED`]) says this connection's cursor has left the
/// window: the host synthesizes it when a connection disconnects, and a client
/// drops that connection's entry instead of drawing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CursorPresence {
    /// The host's connection id. Zero on a client's own outgoing message.
    pub connection: u64,
    /// The window the pointer is over. Never zero.
    pub window: u32,
    /// Horizontal position in millionths, `0..=1_000_000`.
    pub x: u32,
    /// Vertical position in millionths, `0..=1_000_000`.
    pub y: u32,
    /// Held pointer buttons, bit N for button N; bit 7 means removed.
    pub buttons: u8,
}

/// [`CursorPresence::buttons`] bit: this connection's cursor has left.
///
/// One kind carries both presence and its removal so a window close and a
/// disconnect need no second message. The bit is never a real button: the
/// pointer protocol numbers buttons from zero and a client masks its own
/// buttons below this bit.
pub const CURSOR_PRESENCE_REMOVED: u8 = 1 << 7;

/// One pointer event, targeted at a window.
///
/// `x` and `y` are millionths of the window's width and height, so the same
/// event means the same place whatever the window's pixel size or the client's
/// scale factor. `button` names the button for a press or release and is zero
/// otherwise. `amount` is thousandths of a scroll step and zero for anything
/// but scroll.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PointerInput {
    /// The host window the event is for. Never zero.
    pub window: WindowId,
    /// Horizontal position in millionths, `0..=1_000_000`.
    pub x: u32,
    /// Vertical position in millionths, `0..=1_000_000`.
    pub y: u32,
    /// Motion, button or scroll.
    pub kind: PointerKind,
    /// The button a press or release names, zero otherwise.
    pub button: u8,
    /// Thousandths of a scroll step, signed; zero for anything but scroll.
    pub amount: i32,
}

// ── InputHello capabilities ──────────────────────────────────────

/// [`ControlMessage::InputHello`](super::control::ControlMessage::InputHello)
/// bit: the client can commit text.
pub const INPUT_CAP_TEXT: u16 = 1 << 0;
/// Bit: the client can send IME commits as text.
pub const INPUT_CAP_IME_COMMIT: u16 = 1 << 1;
/// Bit: the client sends scroll steps.
pub const INPUT_CAP_SCROLL: u16 = 1 << 2;
/// Bit: the client sends absolute pointer positions, not deltas.
pub const INPUT_CAP_ABSOLUTE_POINTER: u16 = 1 << 3;

// ── Modifier bits ───────────────────────────────────────────────

/// Shift is held.
pub const INPUT_MODIFIER_SHIFT: u16 = 1 << 0;
/// Control is held.
pub const INPUT_MODIFIER_CTRL: u16 = 1 << 1;
/// Alt is held.
pub const INPUT_MODIFIER_ALT: u16 = 1 << 2;
/// The logo (Super/Command/Windows) key is held.
pub const INPUT_MODIFIER_LOGO: u16 = 1 << 3;
/// Caps lock is on.
pub const INPUT_MODIFIER_CAPS: u16 = 1 << 4;
/// Num lock is on.
pub const INPUT_MODIFIER_NUM: u16 = 1 << 5;

// ── Release and rejection reasons ───────────────────────────────

/// `ControlReleased`: the holder gave the lease up.
pub const CONTROL_RELEASE_RELEASED: u16 = 1;
/// `ControlReleased`: the lease timed out.
pub const CONTROL_RELEASE_TIMEOUT: u16 = 2;
/// `ControlReleased`: the holder disconnected.
pub const CONTROL_RELEASE_DISCONNECT: u16 = 3;
/// `ControlReleased`: the host revoked the lease.
pub const CONTROL_RELEASE_REVOKED: u16 = 4;

/// `InputRejected`: the sender is not this window's controller.
pub const INPUT_REJECT_NOT_CONTROLLER: u16 = 1;
/// `InputRejected`: the sender holds no lease at all.
pub const INPUT_REJECT_NO_LEASE: u16 = 2;
/// `InputRejected`: the sender's lease has been superseded.
pub const INPUT_REJECT_STALE_LEASE: u16 = 3;
/// `InputRejected`: the window no longer exists.
pub const INPUT_REJECT_WINDOW_GONE: u16 = 4;

// ── Control-request rejection reasons ───────────────────────────

/// `ControlRejected`: another request is already pending on the window.
pub const CONTROL_REJECT_BUSY: u16 = 1;
/// `ControlRejected`: the controller declined the handoff.
pub const CONTROL_REJECT_DECLINED: u16 = 2;
/// `ControlRejected`: the sender is not the window's controller.
pub const CONTROL_REJECT_NOT_CONTROLLER: u16 = 3;
/// `ControlRejected`: the request named a lease that has been superseded.
pub const CONTROL_REJECT_STALE: u16 = 4;
/// `ControlRejected`: the request waited too long for an answer.
pub const CONTROL_REJECT_TIMEOUT: u16 = 5;
/// `ControlRejected`: the controller still holds a pointer button, so a
/// handoff would steal a drag.
pub const CONTROL_REJECT_DRAG_HELD: u16 = 6;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v4::WireError;
    use crate::v4::control::{
        ControlMessage, DecodedControl, KIND_CONTROL_DECISION, KIND_CONTROL_GRANTED,
        KIND_CONTROL_REJECTED, KIND_CONTROL_RELEASED, KIND_CONTROL_REQUEST, KIND_CONTROL_REQUESTED,
        KIND_CURSOR_PRESENCE, KIND_INPUT_HELLO, KIND_INPUT_REJECTED, KIND_KEY_INPUT,
        KIND_POINTER_INPUT, TAG_CONTROL_LEASE, TAG_CONTROLLER_LABEL, TAG_DECISION_ACCEPT,
        TAG_INPUT_ACTION, TAG_INPUT_CAPABILITIES, TAG_INPUT_CLIENT_LAYOUT, TAG_INPUT_MODE,
        TAG_INPUT_MODIFIERS, TAG_KEY_SYMBOL, TAG_KEY_TEXT, TAG_KEY_USAGE, TAG_MESSAGE_WINDOW,
        TAG_POINTER_AMOUNT, TAG_POINTER_BUTTON, TAG_POINTER_KIND, TAG_POINTER_X, TAG_POINTER_Y,
        TAG_REJECT_REASON, TAG_RELEASE_REASON, TAG_REQUEST_ID, TAG_REQUEST_REJECT_REASON,
        TAG_REQUESTER_LABEL, decode_control_message, encode_control_message,
    };
    use crate::v4::wire::{Envelope, MAX_CONTROL_BODY, put_tlv, read_tlvs};

    fn body_of(entries: &[(u16, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (tag, value) in entries {
            put_tlv(&mut body, *tag, value);
        }
        body
    }

    fn encoded(message: &ControlMessage) -> Envelope {
        encode_control_message(message).expect("message encodes")
    }

    fn round_trip(message: &ControlMessage) -> ControlMessage {
        match decode_control_message(&encoded(message)).expect("message decodes") {
            DecodedControl::Message(message) => message,
            other => panic!("a known message decoded as {other:?}"),
        }
    }

    fn body(message: &ControlMessage) -> Vec<(u16, Vec<u8>)> {
        read_tlvs(&encoded(message).body)
            .expect("body is a TLV list")
            .into_iter()
            .map(|tlv| (tlv.tag, tlv.value.to_vec()))
            .collect()
    }

    fn value(message: &ControlMessage, tag: u16) -> Option<Vec<u8>> {
        body(message)
            .into_iter()
            .find(|(found, _)| *found == tag)
            .map(|(_, value)| value)
    }

    #[test]
    fn an_input_hello_round_trips_with_its_mode_and_capabilities() {
        let capabilities =
            INPUT_CAP_TEXT | INPUT_CAP_IME_COMMIT | INPUT_CAP_SCROLL | INPUT_CAP_ABSOLUTE_POINTER;
        let message = ControlMessage::InputHello {
            mode: InputMode::Physical,
            capabilities,
            client_layout: Some("fr(azerty)".to_string()),
        };

        assert_eq!(message.kind(), KIND_INPUT_HELLO);
        assert_eq!(KIND_INPUT_HELLO, 0x010D);
        assert_eq!(round_trip(&message), message);
        assert_eq!(value(&message, TAG_INPUT_MODE), Some(vec![1]));
        assert_eq!(
            value(&message, TAG_INPUT_CAPABILITIES),
            Some(capabilities.to_le_bytes().to_vec())
        );
        assert_eq!(
            value(&message, TAG_INPUT_CLIENT_LAYOUT),
            Some(b"fr(azerty)".to_vec())
        );

        // Both modes name a byte and read back; an absent diagnostic layout
        // travels as an absent tag, not as an empty string.
        for (mode, byte) in [(InputMode::Logical, 0u8), (InputMode::Physical, 1)] {
            assert_eq!(mode.to_byte(), byte);
            let message = ControlMessage::InputHello {
                mode,
                capabilities: 0,
                client_layout: None,
            };
            assert_eq!(round_trip(&message), message);
            assert_eq!(value(&message, TAG_INPUT_MODE), Some(vec![byte]));
            assert_eq!(value(&message, TAG_INPUT_CLIENT_LAYOUT), None);
        }
        assert_eq!(InputMode::from_byte(0), Some(InputMode::Logical));
        assert_eq!(InputMode::from_byte(1), Some(InputMode::Physical));
        assert_eq!(InputMode::from_byte(2), None);

        // A mode byte this build does not define is refused, not read as
        // logical.
        let envelope = Envelope {
            kind: KIND_INPUT_HELLO,
            flags: 0,
            body: body_of(&[
                (TAG_INPUT_MODE, &[2]),
                (TAG_INPUT_CAPABILITIES, &0u16.to_le_bytes()),
            ]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::BadControlField {
                field: "mode",
                value: 2,
            })
        );

        // A layout tag that is not UTF-8 is not a layout.
        let envelope = Envelope {
            kind: KIND_INPUT_HELLO,
            flags: 0,
            body: body_of(&[
                (TAG_INPUT_MODE, &[0]),
                (TAG_INPUT_CAPABILITIES, &0u16.to_le_bytes()),
                (TAG_INPUT_CLIENT_LAYOUT, &[0xFF, 0xFE]),
            ]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::BadControlText {
                field: "client_layout",
            })
        );

        // The capability bits name text, IME commits, scroll and absolute
        // pointers.
        assert_eq!(INPUT_CAP_TEXT, 1 << 0);
        assert_eq!(INPUT_CAP_IME_COMMIT, 1 << 1);
        assert_eq!(INPUT_CAP_SCROLL, 1 << 2);
        assert_eq!(INPUT_CAP_ABSOLUTE_POINTER, 1 << 3);
    }

    #[test]
    fn a_logical_key_carries_symbol_text_and_modifiers() {
        let input = KeyInput {
            window: 0x0102_0304_0506_0708,
            mode: InputMode::Logical,
            action: KeyAction::Down,
            symbol: 0x00E9, // XKB keysym for é
            usage: 0,
            modifiers: INPUT_MODIFIER_SHIFT | INPUT_MODIFIER_CTRL,
            text: Some("é".to_string()),
        };
        let message = ControlMessage::KeyInput(input.clone());

        assert_eq!(message.kind(), KIND_KEY_INPUT);
        assert_eq!(round_trip(&message), message);
        assert_eq!(
            value(&message, TAG_MESSAGE_WINDOW),
            Some(input.window.to_le_bytes().to_vec())
        );
        assert_eq!(value(&message, TAG_INPUT_MODE), Some(vec![0]));
        assert_eq!(value(&message, TAG_INPUT_ACTION), Some(vec![0]));
        assert_eq!(
            value(&message, TAG_KEY_SYMBOL),
            Some(0x00E9u32.to_le_bytes().to_vec())
        );
        assert_eq!(
            value(&message, TAG_INPUT_MODIFIERS),
            Some(
                (INPUT_MODIFIER_SHIFT | INPUT_MODIFIER_CTRL)
                    .to_le_bytes()
                    .to_vec()
            )
        );
        assert_eq!(value(&message, TAG_KEY_TEXT), Some("é".as_bytes().to_vec()));

        // The modifiers are an explicit bitmask, not a layout-dependent byte.
        assert_eq!(INPUT_MODIFIER_SHIFT, 1 << 0);
        assert_eq!(INPUT_MODIFIER_CTRL, 1 << 1);
        assert_eq!(INPUT_MODIFIER_ALT, 1 << 2);
        assert_eq!(INPUT_MODIFIER_LOGO, 1 << 3);
        assert_eq!(INPUT_MODIFIER_CAPS, 1 << 4);
        assert_eq!(INPUT_MODIFIER_NUM, 1 << 5);

        // No committed text is an absent tag, not an empty string.
        let bare = KeyInput {
            text: None,
            action: KeyAction::Repeat,
            ..input.clone()
        };
        let message = ControlMessage::KeyInput(bare);
        assert_eq!(round_trip(&message), message);
        assert_eq!(value(&message, TAG_KEY_TEXT), None);
        assert_eq!(value(&message, TAG_INPUT_ACTION), Some(vec![2]));

        // Invalid UTF-8 in the commit is refused rather than replaced.
        let envelope = Envelope {
            kind: KIND_KEY_INPUT,
            flags: 0,
            body: body_of(&[
                (TAG_MESSAGE_WINDOW, &7u64.to_le_bytes()),
                (TAG_INPUT_MODE, &[0]),
                (TAG_INPUT_ACTION, &[0]),
                (TAG_KEY_SYMBOL, &0x61u32.to_le_bytes()),
                (TAG_KEY_USAGE, &0u16.to_le_bytes()),
                (TAG_INPUT_MODIFIERS, &0u16.to_le_bytes()),
                (TAG_KEY_TEXT, &[0xFF, 0xFE]),
            ]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::BadControlText { field: "text" })
        );
    }

    #[test]
    fn a_physical_key_carries_a_hid_usage() {
        let input = KeyInput {
            window: 7,
            mode: InputMode::Physical,
            action: KeyAction::Up,
            symbol: 0,
            usage: 0x04, // HID usage for "a"
            modifiers: 0,
            text: None,
        };
        let message = ControlMessage::KeyInput(input.clone());

        assert_eq!(round_trip(&message), message);
        assert_eq!(value(&message, TAG_INPUT_MODE), Some(vec![1]));
        assert_eq!(value(&message, TAG_INPUT_ACTION), Some(vec![1]));
        assert_eq!(
            value(&message, TAG_KEY_USAGE),
            Some(0x04u16.to_le_bytes().to_vec())
        );
        assert_eq!(
            value(&message, TAG_KEY_SYMBOL),
            Some(0u32.to_le_bytes().to_vec()),
            "the logical field travels too; zero means no symbol"
        );

        for (action, byte) in [
            (KeyAction::Down, 0u8),
            (KeyAction::Up, 1),
            (KeyAction::Repeat, 2),
        ] {
            assert_eq!(action.to_byte(), byte);
            let message = ControlMessage::KeyInput(KeyInput {
                action,
                ..input.clone()
            });
            assert_eq!(round_trip(&message), message, "action {action:?}");
        }
        assert_eq!(KeyAction::from_byte(3), None);

        // An action byte this build does not define is refused.
        let envelope = Envelope {
            kind: KIND_KEY_INPUT,
            flags: 0,
            body: body_of(&[
                (TAG_MESSAGE_WINDOW, &7u64.to_le_bytes()),
                (TAG_INPUT_MODE, &[1]),
                (TAG_INPUT_ACTION, &[3]),
                (TAG_KEY_SYMBOL, &0u32.to_le_bytes()),
                (TAG_KEY_USAGE, &0x04u16.to_le_bytes()),
                (TAG_INPUT_MODIFIERS, &0u16.to_le_bytes()),
            ]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::BadControlField {
                field: "action",
                value: 3,
            })
        );
    }

    #[test]
    fn a_pointer_button_and_scroll_round_trip() {
        let motion = PointerInput {
            window: 7,
            x: 0,
            y: POINTER_COORDINATE_MAX,
            kind: PointerKind::Motion,
            button: 0,
            amount: 0,
        };
        let message = ControlMessage::PointerInput(motion);
        assert_eq!(message.kind(), KIND_POINTER_INPUT);
        assert_eq!(round_trip(&message), message);
        assert_eq!(
            value(&message, TAG_MESSAGE_WINDOW),
            Some(7u64.to_le_bytes().to_vec())
        );
        assert_eq!(
            value(&message, TAG_POINTER_X),
            Some(0u32.to_le_bytes().to_vec())
        );
        assert_eq!(
            value(&message, TAG_POINTER_Y),
            Some(POINTER_COORDINATE_MAX.to_le_bytes().to_vec())
        );
        assert_eq!(value(&message, TAG_POINTER_KIND), Some(vec![0]));
        assert_eq!(value(&message, TAG_POINTER_BUTTON), Some(vec![0]));
        assert_eq!(
            value(&message, TAG_POINTER_AMOUNT),
            Some(0i32.to_le_bytes().to_vec())
        );

        // A press, a release and both scroll axes. A negative amount is a
        // negative `i32`, not a wrapped unsigned value.
        let cases = [
            (
                PointerInput {
                    window: 8,
                    x: 500_000,
                    y: 250_000,
                    kind: PointerKind::ButtonDown,
                    button: 1,
                    amount: 0,
                },
                1u8,
            ),
            (
                PointerInput {
                    window: 8,
                    x: 500_000,
                    y: 250_000,
                    kind: PointerKind::ButtonUp,
                    button: 1,
                    amount: 0,
                },
                2,
            ),
            (
                PointerInput {
                    window: 8,
                    x: 500_000,
                    y: 250_000,
                    kind: PointerKind::ScrollVertical,
                    button: 0,
                    amount: -120,
                },
                3,
            ),
            (
                PointerInput {
                    window: 8,
                    x: 500_000,
                    y: 250_000,
                    kind: PointerKind::ScrollHorizontal,
                    button: 0,
                    amount: 250,
                },
                4,
            ),
        ];
        for (input, byte) in cases {
            assert_eq!(input.kind.to_byte(), byte);
            let message = ControlMessage::PointerInput(input);
            assert_eq!(round_trip(&message), message);
            assert_eq!(value(&message, TAG_POINTER_KIND), Some(vec![byte]));
            assert_eq!(
                value(&message, TAG_POINTER_AMOUNT),
                Some(input.amount.to_le_bytes().to_vec())
            );
        }
        assert_eq!(PointerKind::from_byte(5), None);

        // A coordinate past the normalized range is refused at encode...
        let oversize = PointerInput {
            x: POINTER_COORDINATE_MAX + 1,
            ..motion
        };
        assert_eq!(
            encode_control_message(&ControlMessage::PointerInput(oversize)),
            Err(WireError::BadControlField {
                field: "x",
                value: u64::from(POINTER_COORDINATE_MAX) + 1,
            })
        );

        // ...and at decode, field by field.
        let envelope = Envelope {
            kind: KIND_POINTER_INPUT,
            flags: 0,
            body: body_of(&[
                (TAG_MESSAGE_WINDOW, &7u64.to_le_bytes()),
                (TAG_POINTER_X, &(POINTER_COORDINATE_MAX + 1).to_le_bytes()),
                (TAG_POINTER_Y, &0u32.to_le_bytes()),
                (TAG_POINTER_KIND, &[0]),
                (TAG_POINTER_BUTTON, &[0]),
                (TAG_POINTER_AMOUNT, &0i32.to_le_bytes()),
            ]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::BadControlField {
                field: "x",
                value: u64::from(POINTER_COORDINATE_MAX) + 1,
            })
        );

        let envelope = Envelope {
            kind: KIND_POINTER_INPUT,
            flags: 0,
            body: body_of(&[
                (TAG_MESSAGE_WINDOW, &7u64.to_le_bytes()),
                (TAG_POINTER_X, &0u32.to_le_bytes()),
                (TAG_POINTER_Y, &(POINTER_COORDINATE_MAX + 1).to_le_bytes()),
                (TAG_POINTER_KIND, &[0]),
                (TAG_POINTER_BUTTON, &[0]),
                (TAG_POINTER_AMOUNT, &0i32.to_le_bytes()),
            ]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::BadControlField {
                field: "y",
                value: u64::from(POINTER_COORDINATE_MAX) + 1,
            })
        );

        // A kind byte this build does not define names no gesture.
        let envelope = Envelope {
            kind: KIND_POINTER_INPUT,
            flags: 0,
            body: body_of(&[
                (TAG_MESSAGE_WINDOW, &7u64.to_le_bytes()),
                (TAG_POINTER_X, &0u32.to_le_bytes()),
                (TAG_POINTER_Y, &0u32.to_le_bytes()),
                (TAG_POINTER_KIND, &[6]),
                (TAG_POINTER_BUTTON, &[0]),
                (TAG_POINTER_AMOUNT, &0i32.to_le_bytes()),
            ]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::BadControlField {
                field: "pointer kind",
                value: 6,
            })
        );
    }

    #[test]
    fn a_control_lease_message_round_trips() {
        let request = ControlMessage::ControlRequest { window: 7 };
        assert_eq!(request.kind(), KIND_CONTROL_REQUEST);
        assert_eq!(KIND_CONTROL_REQUEST, 0x010E);
        assert_eq!(round_trip(&request), request);
        assert_eq!(
            value(&request, TAG_MESSAGE_WINDOW),
            Some(7u64.to_le_bytes().to_vec())
        );

        let requested = ControlMessage::ControlRequested {
            window: 7,
            request_id: 0x0102_0304_0506_0708,
            requester_label: Some("viewer-2".to_string()),
        };
        assert_eq!(requested.kind(), KIND_CONTROL_REQUESTED);
        assert_eq!(KIND_CONTROL_REQUESTED, 0x010F);
        assert_eq!(round_trip(&requested), requested);
        assert_eq!(
            value(&requested, TAG_REQUEST_ID),
            Some(0x0102_0304_0506_0708u64.to_le_bytes().to_vec())
        );
        assert_eq!(
            value(&requested, TAG_REQUESTER_LABEL),
            Some(b"viewer-2".to_vec())
        );

        for accept in [true, false] {
            let decision = ControlMessage::ControlDecision {
                request_id: 0x0102_0304_0506_0708,
                accept,
            };
            assert_eq!(decision.kind(), KIND_CONTROL_DECISION);
            assert_eq!(KIND_CONTROL_DECISION, 0x0110);
            assert_eq!(round_trip(&decision), decision);
            assert_eq!(
                value(&decision, TAG_DECISION_ACCEPT),
                Some(vec![u8::from(accept)])
            );
        }

        let granted = ControlMessage::ControlGranted {
            window: 7,
            controller_label: Some("desk".to_string()),
            lease: 42,
        };
        assert_eq!(granted.kind(), KIND_CONTROL_GRANTED);
        assert_eq!(KIND_CONTROL_GRANTED, 0x0111);
        assert_eq!(round_trip(&granted), granted);
        assert_eq!(
            value(&granted, TAG_CONTROL_LEASE),
            Some(42u64.to_le_bytes().to_vec())
        );
        assert_eq!(
            value(&granted, TAG_CONTROLLER_LABEL),
            Some(b"desk".to_vec())
        );

        // A release names why it happened; the three other reasons are
        // distinct and survive the wire.
        for (reason, code) in [
            (CONTROL_RELEASE_RELEASED, 1u16),
            (CONTROL_RELEASE_TIMEOUT, 2),
            (CONTROL_RELEASE_DISCONNECT, 3),
            (CONTROL_RELEASE_REVOKED, 4),
        ] {
            assert_eq!(reason, code);
            let released = ControlMessage::ControlReleased { window: 7, reason };
            assert_eq!(released.kind(), KIND_CONTROL_RELEASED);
            assert_eq!(round_trip(&released), released);
            assert_eq!(
                value(&released, TAG_RELEASE_REASON),
                Some(reason.to_le_bytes().to_vec())
            );
        }
        assert_eq!(KIND_CONTROL_RELEASED, 0x0112);

        // Rejection reasons are the host's statement about why it refused.
        for (reason, code) in [
            (INPUT_REJECT_NOT_CONTROLLER, 1u16),
            (INPUT_REJECT_NO_LEASE, 2),
            (INPUT_REJECT_STALE_LEASE, 3),
            (INPUT_REJECT_WINDOW_GONE, 4),
        ] {
            assert_eq!(reason, code);
            let rejected = ControlMessage::InputRejected { window: 7, reason };
            assert_eq!(rejected.kind(), KIND_INPUT_REJECTED);
            assert_eq!(KIND_INPUT_REJECTED, 0x0115);
            assert_eq!(round_trip(&rejected), rejected);
            assert_eq!(
                value(&rejected, TAG_REJECT_REASON),
                Some(reason.to_le_bytes().to_vec())
            );
        }

        // A request's refusal names the window, the host-assigned request id
        // and why. Every reason is distinct and survives the wire.
        for (reason, code) in [
            (CONTROL_REJECT_BUSY, 1u16),
            (CONTROL_REJECT_DECLINED, 2),
            (CONTROL_REJECT_NOT_CONTROLLER, 3),
            (CONTROL_REJECT_STALE, 4),
            (CONTROL_REJECT_TIMEOUT, 5),
            (CONTROL_REJECT_DRAG_HELD, 6),
        ] {
            assert_eq!(reason, code);
            let rejected = ControlMessage::ControlRejected {
                window: 7,
                request_id: 0x0102_0304_0506_0708,
                reason,
            };
            assert_eq!(rejected.kind(), KIND_CONTROL_REJECTED);
            assert_eq!(KIND_CONTROL_REJECTED, 0x0116);
            assert_eq!(round_trip(&rejected), rejected);
            assert_eq!(
                value(&rejected, TAG_REQUEST_ID),
                Some(0x0102_0304_0506_0708u64.to_le_bytes().to_vec())
            );
            assert_eq!(
                value(&rejected, TAG_REQUEST_REJECT_REASON),
                Some(reason.to_le_bytes().to_vec())
            );
        }

        // A reason this build does not name still travels: a later reason is
        // not a decode failure.
        let unknown = ControlMessage::InputRejected {
            window: 7,
            reason: 99,
        };
        assert_eq!(round_trip(&unknown), unknown);

        // Window 0 names no window, on encode and on decode.
        for message in [
            ControlMessage::ControlRequest { window: 0 },
            ControlMessage::ControlRequested {
                window: 0,
                request_id: 1,
                requester_label: None,
            },
            ControlMessage::ControlGranted {
                window: 0,
                controller_label: None,
                lease: 1,
            },
            ControlMessage::ControlReleased {
                window: 0,
                reason: CONTROL_RELEASE_RELEASED,
            },
            ControlMessage::InputRejected {
                window: 0,
                reason: INPUT_REJECT_NOT_CONTROLLER,
            },
            ControlMessage::ControlRejected {
                window: 0,
                request_id: 1,
                reason: CONTROL_REJECT_BUSY,
            },
        ] {
            assert_eq!(
                encode_control_message(&message),
                Err(WireError::ZeroWindowId),
                "{message:?}"
            );
        }
        let envelope = Envelope {
            kind: KIND_CONTROL_REQUEST,
            flags: 0,
            body: body_of(&[(TAG_MESSAGE_WINDOW, &0u64.to_le_bytes())]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::ZeroWindowId)
        );

        // A decision that is neither accept nor decline is not a decision.
        let envelope = Envelope {
            kind: KIND_CONTROL_DECISION,
            flags: 0,
            body: body_of(&[
                (TAG_REQUEST_ID, &1u64.to_le_bytes()),
                (TAG_DECISION_ACCEPT, &[2]),
            ]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::BadControlField {
                field: "accept",
                value: 2,
            })
        );

        // An absent label is an absent tag, not an empty label.
        let bare = ControlMessage::ControlGranted {
            window: 7,
            controller_label: None,
            lease: 9,
        };
        assert_eq!(round_trip(&bare), bare);
        assert_eq!(value(&bare, TAG_CONTROLLER_LABEL), None);

        // The eleven kinds are consecutive through cursor presence; 0x0118 is
        // still free and must decode as unknown.
        let kinds = [
            KIND_INPUT_HELLO,
            KIND_CONTROL_REQUEST,
            KIND_CONTROL_REQUESTED,
            KIND_CONTROL_DECISION,
            KIND_CONTROL_GRANTED,
            KIND_CONTROL_RELEASED,
            KIND_KEY_INPUT,
            KIND_POINTER_INPUT,
            KIND_INPUT_REJECTED,
            KIND_CONTROL_REJECTED,
            KIND_CURSOR_PRESENCE,
        ];
        for (offset, kind) in kinds.into_iter().enumerate() {
            assert_eq!(kind, 0x010D + offset as u16);
        }
        let envelope = Envelope {
            kind: 0x0118,
            flags: 0,
            body: Vec::new(),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Ok(DecodedControl::Unknown {
                kind: 0x0118,
                flags: 0,
            })
        );
    }

    #[test]
    fn a_request_rejection_carries_its_request_id_and_reason() {
        let rejected = ControlMessage::ControlRejected {
            window: 9,
            request_id: 0x0102_0304_0506_0708,
            reason: CONTROL_REJECT_DRAG_HELD,
        };
        assert_eq!(rejected.kind(), KIND_CONTROL_REJECTED);
        assert_eq!(KIND_CONTROL_REJECTED, 0x0116);
        assert_eq!(round_trip(&rejected), rejected);
        assert_eq!(
            value(&rejected, TAG_MESSAGE_WINDOW),
            Some(9u64.to_le_bytes().to_vec())
        );
        assert_eq!(
            value(&rejected, TAG_REQUEST_ID),
            Some(0x0102_0304_0506_0708u64.to_le_bytes().to_vec())
        );
        assert_eq!(
            value(&rejected, TAG_REQUEST_REJECT_REASON),
            Some(CONTROL_REJECT_DRAG_HELD.to_le_bytes().to_vec())
        );

        // Window 0 names no window, on encode and on decode.
        assert_eq!(
            encode_control_message(&ControlMessage::ControlRejected {
                window: 0,
                request_id: 1,
                reason: CONTROL_REJECT_BUSY,
            }),
            Err(WireError::ZeroWindowId)
        );
        let envelope = Envelope {
            kind: KIND_CONTROL_REJECTED,
            flags: 0,
            body: body_of(&[
                (TAG_MESSAGE_WINDOW, &0u64.to_le_bytes()),
                (TAG_REQUEST_ID, &1u64.to_le_bytes()),
                (
                    TAG_REQUEST_REJECT_REASON,
                    &CONTROL_REJECT_BUSY.to_le_bytes(),
                ),
            ]),
        };
        assert_eq!(
            decode_control_message(&envelope),
            Err(WireError::ZeroWindowId)
        );
    }

    #[test]
    fn every_input_message_stays_in_the_control_block() {
        let messages = [
            ControlMessage::InputHello {
                mode: InputMode::Logical,
                capabilities: INPUT_CAP_TEXT,
                client_layout: Some("us".to_string()),
            },
            ControlMessage::ControlRequest { window: 7 },
            ControlMessage::ControlRequested {
                window: 7,
                request_id: 1,
                requester_label: Some("v".to_string()),
            },
            ControlMessage::ControlDecision {
                request_id: 1,
                accept: true,
            },
            ControlMessage::ControlGranted {
                window: 7,
                controller_label: Some("c".to_string()),
                lease: 1,
            },
            ControlMessage::ControlReleased {
                window: 7,
                reason: CONTROL_RELEASE_REVOKED,
            },
            ControlMessage::KeyInput(KeyInput {
                window: 7,
                mode: InputMode::Logical,
                action: KeyAction::Down,
                symbol: 0x61,
                usage: 0,
                modifiers: 0,
                text: Some("a".to_string()),
            }),
            ControlMessage::PointerInput(PointerInput {
                window: 7,
                x: 1,
                y: 2,
                kind: PointerKind::ScrollVertical,
                button: 0,
                amount: -1,
            }),
            ControlMessage::InputRejected {
                window: 7,
                reason: INPUT_REJECT_NO_LEASE,
            },
            ControlMessage::ControlRejected {
                window: 7,
                request_id: 1,
                reason: CONTROL_REJECT_TIMEOUT,
            },
        ];

        for message in &messages {
            for (tag, _) in body(message) {
                assert!(
                    (0x0262..=0x7FFF).contains(&tag),
                    "{message:?} put tag {tag:#06x} in its top-level body"
                );
            }
            assert_eq!(round_trip(message), *message, "{message:?}");
        }
    }

    #[test]
    fn an_input_body_over_the_control_limit_is_refused() {
        // A commit of the largest size one TLV can carry still pushes the
        // whole message past the control body ceiling.
        let input = KeyInput {
            window: 7,
            mode: InputMode::Logical,
            action: KeyAction::Down,
            symbol: 0x61,
            usage: 0,
            modifiers: 0,
            text: Some("a".repeat(u16::MAX as usize)),
        };
        match encode_control_message(&ControlMessage::KeyInput(input)) {
            Err(WireError::BodyTooLarge { len, max }) => {
                assert!(len > max, "the body is {len} bytes over a {max}-byte limit");
                assert_eq!(max, MAX_CONTROL_BODY);
            }
            other => panic!("a body over the ceiling is refused, got {other:?}"),
        }

        // A text longer than a TLV value can name is refused before framing,
        // not truncated into a different message.
        let input = KeyInput {
            window: 7,
            mode: InputMode::Logical,
            action: KeyAction::Down,
            symbol: 0x61,
            usage: 0,
            modifiers: 0,
            text: Some("a".repeat(u16::MAX as usize + 1)),
        };
        assert_eq!(
            encode_control_message(&ControlMessage::KeyInput(input)),
            Err(WireError::ControlValueTooLong {
                field: "text",
                len: u16::MAX as usize + 1,
                max: u16::MAX as usize,
            })
        );
    }
}
