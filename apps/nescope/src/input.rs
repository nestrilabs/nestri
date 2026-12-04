//! Programmatic input injection into the Smithay seat.
//!
//! Unlike the proxy version, nescope does **not** receive input from a host
//! compositor.  Instead callers (e.g. a streaming server, a test harness, or
//! a control socket handler) send [`InputEvent`]s over a
//! [`calloop::channel::Channel`] that is registered in the event loop.
//!
//! # Usage
//!
//! ```ignore
//! // Obtained when calling NescopeState::new()
//! let input_tx: calloop::channel::Sender<InputEvent> = ...;
//!
//! // From any thread:
//! input_tx.send(InputEvent::KeyDown { keycode: 28 }).unwrap(); // evdev KEY_ENTER
//! ```
//!
//! Keycodes follow the Linux evdev convention (the same as used in
//! Moonshine's `CompositorInputEvent`).  The compositor adds 8 to convert
//! them to X11/xkbcommon keycodes before passing them to Smithay.
//!
//! # Targeted input
//!
//! The v4 input IPC addresses every event at a host window.  [`decode_ipc_frame`]
//! reads the versioned targeted frame and [`process_targeted_input`] refuses an
//! unmapped window before focusing or injecting, then resolves the window and
//! injects a keysym, committed text, or a window-normalized pointer position.
//! A key's XKB keysym is mapped onto the host keymap together with the shift
//! level that produces it, and the client's explicit modifier mask is
//! authoritative: the seat's Shift/Ctrl/Alt/Logo state is reconciled to the mask
//! before the key is injected. A physical key's USB HID usage is translated to
//! its evdev keycode; a pointer's millionths are scaled into that window's own
//! geometry.

#![allow(dead_code)]
use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState};
use smithay::input::keyboard::{FilterResult, Keycode, Keysym, xkb};
use smithay::input::pointer::{AxisFrame, ButtonEvent, MotionEvent, RelativeMotionEvent};
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER};
use smithay::wayland::pointer_constraints::{PointerConstraint, with_pointer_constraint};
use smithay::wayland::seat::WaylandFocus;

use nesprotocol::input::{self as nestri_input, DecodedInput};
use nesprotocol::v4::ids::WindowId;
use nesprotocol::v4::input::{InputMode, KeyAction, POINTER_COORDINATE_MAX, PointerKind};

use crate::focus::KeyboardFocusTarget;
use crate::state::NescopeState;

// ── Wire protocol constants (mirrors nesprotocol/src/input.rs) ──
const WIRE_INPUT_KEY: u8 = 0;
const WIRE_INPUT_MOUSE_MOVE: u8 = 1;
const WIRE_INPUT_MOUSE_BUTTON: u8 = 2;
const WIRE_INPUT_MOUSE_WHEEL: u8 = 3;
const WIRE_KEY_DOWN: u8 = 1;
const WIRE_BTN_LEFT: u32 = 0x110; // BTN_LEFT
const WIRE_BTN_MIDDLE: u32 = 0x112; // BTN_MIDDLE
const WIRE_BTN_RIGHT: u32 = 0x111; // BTN_RIGHT

// ── Targeted input IPC (mirrors neshub's `TargetedInput::encode`) ──
/// The first byte of a v4 targeted frame; a v2 frame starts with an event type.
const TARGETED_FRAME_VERSION: u8 = 1;
/// The targeted payload is one keyboard event.
const TARGETED_KIND_KEY: u8 = 0;
/// The targeted payload is one pointer event.
const TARGETED_KIND_POINTER: u8 = 1;

// ---------------------------------------------------------------------------
// Public event type
// ---------------------------------------------------------------------------

/// Events that can be injected into the compositor seat programmatically.
///
/// All coordinates are in logical (output-space) pixels.
/// Keycodes are Linux evdev keycodes (NOT X11 keycodes).
#[derive(Debug, Clone)]
pub enum InputEvent {
    // ── Keyboard ─────────────────────────────────────────────────────────
    /// Key pressed.  `keycode` is a Linux evdev keycode (8 will be added
    /// internally to produce an X11 keycode).
    KeyDown { keycode: u32 },
    /// Key released.
    KeyUp { keycode: u32 },

    // ── Keyboard — targeted ──────────────────────────────────────────────
    /// An XKB keysym resolved by the client's own layout.
    ///
    /// `keysym` is the symbolic name's numeric value; the compositor maps it
    /// onto a keycode of the host keymap and holds the keysym's shift level for
    /// the tap. `modifiers` is the client's explicit shift/ctrl/alt/logo mask
    /// and is authoritative: the seat is reconciled to it before injection, and
    /// the level modifier is released again afterwards. A mask-only client
    /// therefore works, and a stale modifier cannot outlive the mask that
    /// describes it.
    KeySym {
        keysym: u32,
        pressed: bool,
        modifiers: u16,
    },
    /// Committed text from an IME or a dead key.
    ///
    /// nescope has no text-input manager, so this falls back to one Unicode
    /// keysym per character, pressed and released on the focused surface.
    TextCommit(String),
    /// An evdev keycode, for a physical (USB HID) key already translated by
    /// [`hid_usage_to_keycode`]. Not a wire event: the targeted decoder turns a
    /// physical usage into this so injection never depends on the layout.
    KeyCode { keycode: u32, pressed: bool },

    // ── Pointer — targeted ───────────────────────────────────────────────
    /// A pointer event addressed to `window`.
    ///
    /// `x`/`y` are millionths of the window's width and height
    /// (`0..=POINTER_COORDINATE_MAX`); they are scaled into the window's
    /// geometry, not the whole output.
    TargetedPointer {
        window: WindowId,
        x: u32,
        y: u32,
        kind: PointerKind,
        button: u8,
        amount: i32,
    },

    // ── Pointer — absolute ───────────────────────────────────────────────
    /// Absolute pointer position.  Coordinates are in the Moonlight client's
    /// coordinate space; they are scaled to the compositor output.
    MouseMoveAbsolute {
        x: f64,
        y: f64,
        /// Client screen width used for coordinate mapping.
        screen_width: f64,
        /// Client screen height used for coordinate mapping.
        screen_height: f64,
    },

    // ── Pointer — relative ───────────────────────────────────────────────
    /// Relative pointer delta in logical pixels.
    MouseMoveRelative { dx: f64, dy: f64 },

    // ── Pointer — buttons ────────────────────────────────────────────────
    /// Mouse button pressed.  `button` is a Linux button code
    /// (e.g. `BTN_LEFT = 0x110`).
    MouseButtonDown { button: u32 },
    /// Mouse button released.
    MouseButtonUp { button: u32 },

    // ── Pointer — scroll ─────────────────────────────────────────────────
    /// Vertical scroll.  Positive = up, negative = down.
    ScrollVertical { amount: f64 },
    /// Horizontal scroll.  Positive = right, negative = left.
    ScrollHorizontal { amount: f64 },
}

// ---------------------------------------------------------------------------
// Injection
// ---------------------------------------------------------------------------

/// Process a single [`InputEvent`] injected from outside the compositor.
///
/// Called from the calloop idle callback after draining the input channel.
pub fn process_input(event: InputEvent, state: &mut NescopeState) {
    let serial = SERIAL_COUNTER.next_serial();
    let time = state.clock.now().as_millis();

    // Track pointer activity for cursor inactivity timer.
    if !matches!(
        event,
        InputEvent::KeyDown { .. }
            | InputEvent::KeyUp { .. }
            | InputEvent::KeySym { .. }
            | InputEvent::KeyCode { .. }
            | InputEvent::TextCommit(_)
    ) {
        state.last_pointer_activity = std::time::Instant::now();
    }

    match event {
        InputEvent::KeyDown { keycode } => {
            if let Some(kb) = state.seat.get_keyboard() {
                // Auto-focus the topmost window if nothing has focus yet.
                if kb.current_focus().is_none() {
                    state.determine_and_apply_focus();
                }
                // evdev → X11/xkbcommon keycode: add 8.
                kb.input::<(), _>(
                    state,
                    Keycode::from(keycode + 8),
                    KeyState::Pressed,
                    serial,
                    time,
                    |_, _, _| FilterResult::Forward,
                );
            }
        }

        InputEvent::KeyUp { keycode } => {
            if let Some(kb) = state.seat.get_keyboard() {
                if kb.current_focus().is_none() {
                    state.determine_and_apply_focus();
                }
                kb.input::<(), _>(
                    state,
                    Keycode::from(keycode + 8),
                    KeyState::Released,
                    serial,
                    time,
                    |_, _, _| FilterResult::Forward,
                );
            }
        }

        InputEvent::KeySym {
            keysym,
            pressed,
            modifiers,
        } => {
            if let Some(kb) = state.seat.get_keyboard() {
                if kb.current_focus().is_none() {
                    state.determine_and_apply_focus();
                }
            }
            inject_keysym(
                state,
                Keysym::new(keysym),
                pressed,
                Modifiers::from_wire(modifiers),
            );
        }

        InputEvent::KeyCode { keycode, pressed } => {
            if let Some(kb) = state.seat.get_keyboard() {
                if kb.current_focus().is_none() {
                    state.determine_and_apply_focus();
                }
            }
            inject_keycode(state, Keycode::from(keycode + 8), pressed);
        }

        InputEvent::TextCommit(text) => {
            if let Some(kb) = state.seat.get_keyboard() {
                if kb.current_focus().is_none() {
                    state.determine_and_apply_focus();
                }
            }
            // No text-input manager is present, so a commit is one Unicode
            // keysym per character, tapped on the focused surface at the level
            // that produces it. The modifiers held before the commit are the
            // ones restored after it: a commit has no explicit mask of its own.
            let restore = current_modifiers(state);
            for keysym in text_keysyms(&text) {
                inject_keysym(state, Keysym::new(keysym), true, restore);
                inject_keysym(state, Keysym::new(keysym), false, restore);
            }
        }

        InputEvent::TargetedPointer {
            window,
            x,
            y,
            kind,
            button,
            amount,
        } => {
            let Some(target) = state.window_by_id(window) else {
                tracing::debug!(
                    window,
                    "refusing targeted pointer for a window that is gone"
                );
                return;
            };
            let Some(geometry) = state.space.element_geometry(&target) else {
                tracing::debug!(window, "targeted window has no geometry");
                return;
            };
            let Some(point) = pointer_in_window(geometry, x, y) else {
                tracing::debug!(window, x, y, "refusing an out-of-range pointer position");
                return;
            };

            state.cursor_position = point;
            state.cursor_initialized = true;
            state.last_pointer_activity = std::time::Instant::now();

            let Some(pointer) = state.seat.get_pointer() else {
                return;
            };
            let focus = (
                KeyboardFocusTarget::Window(target.clone()),
                geometry.loc.to_f64(),
            );
            pointer.motion(
                state,
                Some(focus),
                &MotionEvent {
                    location: point,
                    serial,
                    time,
                },
            );

            match kind {
                PointerKind::Motion => {}
                PointerKind::ButtonDown | PointerKind::ButtonUp => {
                    let Some(code) = button_code(button) else {
                        tracing::debug!(button, "refusing an unknown pointer button");
                        pointer.frame(state);
                        return;
                    };
                    pointer.button(
                        state,
                        &ButtonEvent {
                            serial,
                            time,
                            button: code,
                            state: if kind == PointerKind::ButtonDown {
                                ButtonState::Pressed
                            } else {
                                ButtonState::Released
                            },
                        },
                    );
                }
                PointerKind::ScrollVertical => {
                    // Wire amount is thousandths of a step; wl_pointer's axis
                    // unit is a tenth of a detent, so one step is ten units.
                    pointer.axis(
                        state,
                        AxisFrame::new(time)
                            .source(AxisSource::Wheel)
                            .value(Axis::Vertical, -(f64::from(amount) / 100.0)),
                    );
                }
                PointerKind::ScrollHorizontal => {
                    pointer.axis(
                        state,
                        AxisFrame::new(time)
                            .source(AxisSource::Wheel)
                            .value(Axis::Horizontal, f64::from(amount) / 100.0),
                    );
                }
            }
            pointer.frame(state);
        }

        InputEvent::MouseMoveAbsolute {
            x,
            y,
            screen_width,
            screen_height,
        } => {
            let output_size = state
                .output
                .current_mode()
                .map(|m| m.size)
                .unwrap_or((state.width as i32, state.height as i32).into());

            let new_x = if screen_width > 0.0 {
                x / screen_width * output_size.w as f64
            } else {
                x
            };
            let new_y = if screen_height > 0.0 {
                y / screen_height * output_size.h as f64
            } else {
                y
            };

            state.cursor_position = Point::from((new_x, new_y));
            clamp_cursor(state);

            let under = surface_under(state);
            let pointer = state.seat.get_pointer().unwrap();
            pointer.motion(
                state,
                under,
                &MotionEvent {
                    location: state.cursor_position,
                    serial,
                    time,
                },
            );
            pointer.frame(state);
        }

        InputEvent::MouseMoveRelative { dx, dy } => {
            if !state.cursor_initialized {
                let size = state
                    .output
                    .current_mode()
                    .map(|m| m.size)
                    .unwrap_or((state.width as i32, state.height as i32).into());
                state.cursor_position = Point::from((size.w as f64 / 2.0, size.h as f64 / 2.0));
                state.cursor_initialized = true;
                tracing::debug!("cursor initialized to center: {:?}", state.cursor_position);
            }

            let delta = Point::from((dx, dy));
            let pointer = state.seat.get_pointer().unwrap();

            // Check for a pointer lock constraint.
            let mut locked = false;
            let under = surface_under(state);
            if let Some((ref target, _)) = under {
                if let Some(surf) = target.wl_surface() {
                    with_pointer_constraint(&surf, &pointer, |c| {
                        if let Some(c) = c {
                            if c.is_active() {
                                if let PointerConstraint::Locked(_) = &*c {
                                    locked = true;
                                }
                            }
                        }
                    });
                }
            }

            pointer.relative_motion(
                state,
                under.clone(),
                &RelativeMotionEvent {
                    delta,
                    delta_unaccel: delta,
                    utime: time as u64,
                },
            );

            state.cursor_position += delta;
            clamp_cursor(state);

            if locked {
                pointer.frame(state);
                return;
            }

            pointer.motion(
                state,
                under.clone(),
                &MotionEvent {
                    location: state.cursor_position,
                    serial,
                    time,
                },
            );
            pointer.frame(state);
        }

        InputEvent::MouseButtonDown { button } => {
            let pointer = state.seat.get_pointer().unwrap();
            pointer.button(
                state,
                &ButtonEvent {
                    serial,
                    time,
                    button,
                    state: ButtonState::Pressed,
                },
            );
            pointer.frame(state);
        }

        InputEvent::MouseButtonUp { button } => {
            let pointer = state.seat.get_pointer().unwrap();
            pointer.button(
                state,
                &ButtonEvent {
                    serial,
                    time,
                    button,
                    state: ButtonState::Released,
                },
            );
            pointer.frame(state);
        }

        InputEvent::ScrollVertical { amount } => {
            let pointer = state.seat.get_pointer().unwrap();
            pointer.axis(
                state,
                AxisFrame::new(time)
                    .source(AxisSource::Wheel)
                    .value(Axis::Vertical, -amount),
            );
            pointer.frame(state);
        }

        InputEvent::ScrollHorizontal { amount } => {
            let pointer = state.seat.get_pointer().unwrap();
            pointer.axis(
                state,
                AxisFrame::new(time)
                    .source(AxisSource::Wheel)
                    .value(Axis::Horizontal, amount),
            );
            pointer.frame(state);
        }
    }
}

// ---------------------------------------------------------------------------
// Wire-protocol decoder
// ---------------------------------------------------------------------------

/// Decode a single input event from the neshub wire protocol
/// and convert it to an [`InputEvent`] for the compositor seat.
///
/// Uses the shared [`nesprotocol::input::decode_input_event`] and maps:
/// - Button 0 → `BTN_LEFT` (0x110), 1 → `BTN_MIDDLE` (0x112), 2 → `BTN_RIGHT` (0x111)
/// - Mouse wheel `dy` → `ScrollVertical`
///
/// Returns `None` if the buffer cannot be decoded.
pub fn decode_wire_event(data: &[u8]) -> Option<InputEvent> {
    match nestri_input::decode_input_event(data)? {
        DecodedInput::Key { down, keycode } => Some(if down {
            InputEvent::KeyDown {
                keycode: keycode as u32,
            }
        } else {
            InputEvent::KeyUp {
                keycode: keycode as u32,
            }
        }),
        DecodedInput::MouseMove { dx, dy } => Some(InputEvent::MouseMoveRelative {
            dx: dx as f64,
            dy: dy as f64,
        }),
        DecodedInput::MouseButton { button, down } => {
            let btn = match button {
                0 => 0x110, // BTN_LEFT
                1 => 0x112, // BTN_MIDDLE
                2 => 0x111, // BTN_RIGHT
                _ => return None,
            };
            Some(if down {
                InputEvent::MouseButtonDown { button: btn }
            } else {
                InputEvent::MouseButtonUp { button: btn }
            })
        }
        DecodedInput::MouseWheel { dx: _dx, dy } => {
            Some(InputEvent::ScrollVertical { amount: dy as f64 })
        }
    }
}

// ---------------------------------------------------------------------------
// Targeted frames and injection
// ---------------------------------------------------------------------------

/// One decoded input IPC frame.
///
/// The v4 host writes a targeted frame for every event; a frame beginning with
/// an event type is the older v2 shape and keeps its seat-wide meaning.
#[derive(Debug, Clone)]
pub enum IpcFrame {
    /// A v2 frame with no target: injected at the current focus.
    Legacy(InputEvent),
    /// A v4 frame carrying the window it belongs to.
    Targeted(TargetedInput),
    /// A well-formed target frame that needs no injection.
    ///
    /// The release of a key whose press was committed as text has nothing to
    /// release: the text tap already pressed and released its keysyms.
    Ignored,
}

/// One input event addressed to the host window it belongs to.
#[derive(Debug, Clone)]
pub struct TargetedInput {
    /// The catalog id of the window the event is for.
    pub window: WindowId,
    /// The event to inject into that window.
    pub event: InputEvent,
}

/// Decode one payload from the input IPC.
///
/// A v4 targeted frame is `[version u8 = 1][window u32 LE][kind u8][payload]`.
/// An older frame starts with its event type and is decoded by
/// [`decode_wire_event`]. The two cannot be told apart from the first byte
/// alone — a v2 mouse-move frame also starts with 1 — so a targeted frame must
/// be at least the six-byte header; a v2 frame is at most five bytes.
///
/// Returns `None` for a frame this build cannot read, including a window id of
/// zero (never a catalog id) and an out-of-range pointer coordinate. A
/// well-formed release whose press was committed as text decodes to
/// [`IpcFrame::Ignored`]: the text tap already pressed and released its keys.
pub fn decode_ipc_frame(data: &[u8]) -> Option<IpcFrame> {
    if data.first() == Some(&TARGETED_FRAME_VERSION) && data.len() >= 6 {
        let window = u32::from_le_bytes(data[1..5].try_into().ok()?) as WindowId;
        if window == 0 {
            return None;
        }
        let payload = &data[6..];
        let event = match data[5] {
            TARGETED_KIND_KEY => match decode_targeted_key(payload)? {
                DecodedKey::Event(event) => event,
                DecodedKey::Nothing => return Some(IpcFrame::Ignored),
            },
            TARGETED_KIND_POINTER => decode_targeted_pointer(payload, window)?,
            _ => return None,
        };
        return Some(IpcFrame::Targeted(TargetedInput { window, event }));
    }

    decode_wire_event(data).map(IpcFrame::Legacy)
}

/// A targeted key payload either injects an event or is a release with
/// nothing left to release.
enum DecodedKey {
    Event(InputEvent),
    Nothing,
}

/// Decode a targeted key payload.
///
/// `[mode u8][action u8][symbol u32 LE][usage u16 LE][modifiers u16 LE]`
/// followed by `[text_present u8]` and, when present, `[len u16 LE][utf8]`.
///
/// A key that commits text is a text tap in either mode: its down/repeat
/// becomes [`InputEvent::TextCommit`] and its release is ignored, because the
/// tap already pressed and released its keysyms. Otherwise a logical key's XKB
/// keysym becomes [`InputEvent::KeySym`] and a physical key's USB HID usage is
/// translated to an evdev keycode so injection never depends on the host
/// layout.
fn decode_targeted_key(payload: &[u8]) -> Option<DecodedKey> {
    if payload.len() < 11 {
        return None;
    }
    let mode = InputMode::from_byte(payload[0])?;
    let action = KeyAction::from_byte(payload[1])?;
    let symbol = u32::from_le_bytes(payload[2..6].try_into().ok()?);
    let usage = u16::from_le_bytes(payload[6..8].try_into().ok()?);
    let modifiers = u16::from_le_bytes(payload[8..10].try_into().ok()?);
    let text = match payload[10] {
        0 => None,
        1 => {
            if payload.len() < 13 {
                return None;
            }
            let len = u16::from_le_bytes([payload[11], payload[12]]) as usize;
            let end = 13usize.checked_add(len)?;
            if payload.len() < end {
                return None;
            }
            Some(std::str::from_utf8(&payload[13..end]).ok()?.to_owned())
        }
        _ => return None,
    };

    // A commit is the event, not a key press, in either mode.
    if let Some(text) = text.filter(|text| !text.is_empty()) {
        return Some(if action == KeyAction::Up {
            DecodedKey::Nothing
        } else {
            DecodedKey::Event(InputEvent::TextCommit(text))
        });
    }

    let pressed = action != KeyAction::Up;
    match mode {
        InputMode::Logical => {
            if symbol == 0 {
                return None;
            }
            Some(DecodedKey::Event(InputEvent::KeySym {
                keysym: symbol,
                pressed,
                modifiers,
            }))
        }
        InputMode::Physical => {
            let keycode = hid_usage_to_keycode(usage)?;
            Some(DecodedKey::Event(InputEvent::KeyCode { keycode, pressed }))
        }
    }
}

/// Decode a targeted pointer payload.
///
/// `[x u32 LE][y u32 LE][kind u8][button u8][amount i32 LE]`. Coordinates are
/// millionths of the window; a value past the maximum is refused rather than
/// clamped, because a position outside the window is a sender bug.
fn decode_targeted_pointer(payload: &[u8], window: WindowId) -> Option<InputEvent> {
    if payload.len() < 14 {
        return None;
    }
    let x = u32::from_le_bytes(payload[0..4].try_into().ok()?);
    let y = u32::from_le_bytes(payload[4..8].try_into().ok()?);
    if x > POINTER_COORDINATE_MAX || y > POINTER_COORDINATE_MAX {
        return None;
    }
    let kind = PointerKind::from_byte(payload[8])?;
    let button = payload[9];
    let amount = i32::from_le_bytes(payload[10..14].try_into().ok()?);
    Some(InputEvent::TargetedPointer {
        window,
        x,
        y,
        kind,
        button,
        amount,
    })
}

/// Focus the mapped window `window`, returning whether it exists.
///
/// The catalog id is resolved against the windows currently in the space; an
/// id with no mapped surface is refused before any focus change, so input for a
/// vanished window can never land on whatever happens to be focused.
pub fn focus_window(state: &mut NescopeState, window: WindowId) -> bool {
    let Some(target) = state.window_by_id(window) else {
        return false;
    };
    #[cfg(test)]
    probe::record(probe::Event::Focused(target.clone()));
    state.set_keyboard_focus_to_window(&target);
    true
}

/// Inject one targeted event into its window.
///
/// A press, motion or focus must resolve the window: the event would otherwise
/// land on whatever happens to hold focus. A release is different. The seat may
/// already hold the press, and the window can vanish between the press and its
/// release; refusing the release would leave a key or button down on the host
/// until a later timeout.
///
/// A key release for a target that still exists focuses it first, so the up
/// lands on the surface that received the press rather than on whichever window
/// happens to be focused. A vanished target has no surface left; its release is
/// necessarily seat-wide, which is the only way to lift the key at all.
pub fn process_targeted_input(targeted: TargetedInput, state: &mut NescopeState) {
    if is_release(&targeted.event) {
        if is_key_release(&targeted.event) {
            // `false` means the window vanished after the press; the release
            // falls back to the seat's current focus below.
            focus_window(state, targeted.window);
        }
        inject_targeted_release(targeted.event, state);
        return;
    }

    if state.window_by_id(targeted.window).is_none() {
        tracing::debug!(
            window = targeted.window,
            "refusing targeted input for a window that is not mapped"
        );
        return;
    }

    let focus_first = matches!(
        &targeted.event,
        InputEvent::KeySym { .. }
            | InputEvent::KeyCode { .. }
            | InputEvent::TextCommit(_)
            | InputEvent::TargetedPointer {
                kind: PointerKind::ButtonDown,
                ..
            }
    );
    if focus_first && !focus_window(state, targeted.window) {
        // The window vanished between the refusal check and the focus. Do not
        // inject into whatever happens to hold focus.
        return;
    }

    process_input(targeted.event, state);
}

/// Whether an event only releases state.
///
/// These are the events the seat must receive even when their window is gone:
/// a key or button held at the moment the window disappeared is otherwise down
/// until the host's idle timeout.
fn is_release(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::KeySym { pressed: false, .. }
            | InputEvent::KeyCode { pressed: false, .. }
            | InputEvent::TargetedPointer {
                kind: PointerKind::ButtonUp,
                ..
            }
    )
}

/// Whether a release is a keyboard event that can focus a target.
fn is_key_release(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::KeySym { pressed: false, .. } | InputEvent::KeyCode { pressed: false, .. }
    )
}

/// Inject a release without resolving its window or changing focus.
///
/// The release goes to the seat's current state: a keycode is released as
/// itself, and a button is released at the pointer's current position. A
/// vanished window leaves nothing to move the pointer into, and moving it would
/// be the bug this path exists to avoid.
fn inject_targeted_release(event: InputEvent, state: &mut NescopeState) {
    match event {
        InputEvent::KeySym {
            keysym, modifiers, ..
        } => inject_keysym(
            state,
            Keysym::new(keysym),
            false,
            Modifiers::from_wire(modifiers),
        ),
        InputEvent::KeyCode { keycode, .. } => {
            inject_keycode(state, Keycode::from(keycode + 8), false);
        }
        InputEvent::TargetedPointer {
            kind: PointerKind::ButtonUp,
            button,
            ..
        } => {
            let Some(code) = button_code(button) else {
                tracing::debug!(button, "refusing an unknown pointer button");
                return;
            };
            let Some(pointer) = state.seat.get_pointer() else {
                return;
            };
            let serial = SERIAL_COUNTER.next_serial();
            let time = state.clock.now().as_millis();
            pointer.button(
                state,
                &ButtonEvent {
                    serial,
                    time,
                    button: code,
                    state: ButtonState::Released,
                },
            );
            pointer.frame(state);
        }
        // `is_release` admits only the arms above.
        other => tracing::debug!(?other, "not a release"),
    }
}

/// The modifiers a key event needs.
///
/// Used both for the shift level a keysym was found at and for the client's
/// explicit wire mask. Caps and Num are locks, not held modifiers, and are not
/// reconciled here: they follow their own key events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    /// Shift is held.
    pub shift: bool,
    /// Control is held.
    pub ctrl: bool,
    /// Alt (the left Alt key) is held.
    pub alt: bool,
    /// ISO level 3 shift (AltGr, the right Alt key) is held.
    pub altgr: bool,
    /// The logo (Super/Command/Windows) key is held.
    pub logo: bool,
}

impl Modifiers {
    /// Read the client's explicit wire mask.
    ///
    /// The mask is authoritative for shift/ctrl/alt/logo; caps and num are
    /// locks and are not part of the held state this reconciles.
    pub fn from_wire(mask: u16) -> Self {
        use nesprotocol::v4::input::{
            INPUT_MODIFIER_ALT, INPUT_MODIFIER_CTRL, INPUT_MODIFIER_LOGO, INPUT_MODIFIER_SHIFT,
        };
        Self {
            shift: mask & INPUT_MODIFIER_SHIFT != 0,
            ctrl: mask & INPUT_MODIFIER_CTRL != 0,
            alt: mask & INPUT_MODIFIER_ALT != 0,
            altgr: false,
            logo: mask & INPUT_MODIFIER_LOGO != 0,
        }
    }

    /// The level a keysym was found at needs, in addition to any explicit mask.
    ///
    /// XKB's common four-level key types put base on level 0, Shift on level 1,
    /// AltGr on level 2 and Shift+AltGr on level 3.
    fn for_level(level: u32) -> Option<Self> {
        match level {
            0 => Some(Self::default()),
            1 => Some(Self {
                shift: true,
                ..Self::default()
            }),
            2 => Some(Self {
                altgr: true,
                ..Self::default()
            }),
            3 => Some(Self {
                shift: true,
                altgr: true,
                ..Self::default()
            }),
            _ => None,
        }
    }

    /// Both sets held at once.
    fn union(self, other: Self) -> Self {
        Self {
            shift: self.shift || other.shift,
            ctrl: self.ctrl || other.ctrl,
            alt: self.alt || other.alt,
            altgr: self.altgr || other.altgr,
            logo: self.logo || other.logo,
        }
    }
}

/// Map an XKB keysym onto a keycode and the modifier level that produces it.
///
/// Every layout and shift level is searched, so `A` and `!` find the keycodes
/// they are engraved on and report the Shift level they need; the caller holds
/// that modifier for the tap and then restores the client's explicit state. A
/// keysym the layout cannot produce has no keycode and is refused, as is a
/// keysym only reachable at a level this compositor cannot synthesize.
pub fn keycode_for_keysym(keymap: &xkb::Keymap, keysym: Keysym) -> Option<(Keycode, Modifiers)> {
    for raw in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
        let keycode = Keycode::new(raw);
        for layout in 0..keymap.num_layouts_for_key(keycode) {
            for level in 0..keymap.num_levels_for_key(keycode, layout) {
                if keymap
                    .key_get_syms_by_level(keycode, layout, level)
                    .contains(&keysym)
                {
                    let Some(level_modifiers) = Modifiers::for_level(level) else {
                        continue;
                    };
                    return Some((keycode, level_modifiers));
                }
            }
        }
    }
    None
}

/// The Unicode keysyms a text commit is injected as, one per character.
pub fn text_keysyms(text: &str) -> Vec<u32> {
    text.chars()
        .map(|character| xkb::utf32_to_keysym(character as u32).raw())
        .collect()
}

/// Scale a window-normalized position into the window's space coordinates.
///
/// `x`/`y` are millionths of the window's width and height. The result is the
/// window's position plus the fraction of its size, with the far corner mapping
/// to the window's last pixel rather than one past it. An out-of-range
/// coordinate is `None`: it is a sender bug, never a clamped cursor.
pub fn pointer_in_window(
    window: Rectangle<i32, Logical>,
    x: u32,
    y: u32,
) -> Option<Point<f64, Logical>> {
    if x > POINTER_COORDINATE_MAX || y > POINTER_COORDINATE_MAX {
        return None;
    }
    let fraction_x = f64::from(x) / f64::from(POINTER_COORDINATE_MAX);
    let fraction_y = f64::from(y) / f64::from(POINTER_COORDINATE_MAX);
    let width = window.size.w.max(1);
    let height = window.size.h.max(1);
    let point_x = f64::from(window.loc.x) + fraction_x * f64::from(width);
    let point_y = f64::from(window.loc.y) + fraction_y * f64::from(height);
    // The exact far corner is continuous geometry one pixel past the last
    // addressable pixel; keep the pointer on the surface either way.
    let last_x = f64::from(window.loc.x + width - 1);
    let last_y = f64::from(window.loc.y + height - 1);
    Some(Point::from((point_x.min(last_x), point_y.min(last_y))))
}

// ---------------------------------------------------------------------------
// Injection primitives
// ---------------------------------------------------------------------------

// The canonical modifier keys, as evdev codes. A press uses the left key; a
// release releases whichever side is actually down.
const EVDEV_LEFTSHIFT: u32 = 42;
const EVDEV_RIGHTSHIFT: u32 = 54;
const EVDEV_LEFTCTRL: u32 = 29;
const EVDEV_RIGHTCTRL: u32 = 97;
const EVDEV_LEFTALT: u32 = 56;
const EVDEV_RIGHTALT: u32 = 100;
const EVDEV_LEFTMETA: u32 = 125;
const EVDEV_RIGHTMETA: u32 = 126;

const SHIFT_FAMILY: &[u32] = &[EVDEV_LEFTSHIFT, EVDEV_RIGHTSHIFT];
const CTRL_FAMILY: &[u32] = &[EVDEV_LEFTCTRL, EVDEV_RIGHTCTRL];
const ALT_FAMILY: &[u32] = &[EVDEV_LEFTALT, EVDEV_RIGHTALT];
const META_FAMILY: &[u32] = &[EVDEV_LEFTMETA, EVDEV_RIGHTMETA];
const ALTGR_FAMILY: &[u32] = &[EVDEV_RIGHTALT];

/// Press or release one XKB keycode and tell the test probe about it.
fn inject_keycode(state: &mut NescopeState, keycode: Keycode, pressed: bool) {
    #[cfg(test)]
    probe::record(probe::Event::Key {
        keycode: keycode.raw().saturating_sub(8),
        pressed,
    });
    let Some(keyboard) = state.seat.get_keyboard() else {
        return;
    };
    keyboard.input::<(), _>(
        state,
        keycode,
        if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        },
        SERIAL_COUNTER.next_serial(),
        state.clock.now().as_millis(),
        |_, _, _| FilterResult::Forward,
    );
}

/// The modifiers the seat currently holds.
fn current_modifiers(state: &NescopeState) -> Modifiers {
    let Some(keyboard) = state.seat.get_keyboard() else {
        return Modifiers::default();
    };
    let state = keyboard.modifier_state();
    Modifiers {
        shift: state.shift,
        ctrl: state.ctrl,
        alt: state.alt,
        altgr: state.iso_level3_shift,
        logo: state.logo,
    }
}

/// Hold or release a modifier family so the seat matches `desired`.
///
/// Smithay has no way to set the xkb mask directly, so the reconciler uses the
/// real modifier keys: it presses the left key when the modifier should be
/// held and releases whichever side is down when it should not. This keeps
/// clients' `wl_keyboard.modifiers` in step with the state the keys are
/// injected under.
fn reconcile_modifiers(state: &mut NescopeState, desired: Modifiers) {
    let Some(keyboard) = state.seat.get_keyboard() else {
        return;
    };
    let current = keyboard.modifier_state();

    let families = [
        (current.shift, desired.shift, EVDEV_LEFTSHIFT, SHIFT_FAMILY),
        (current.ctrl, desired.ctrl, EVDEV_LEFTCTRL, CTRL_FAMILY),
        (current.alt, desired.alt, EVDEV_LEFTALT, ALT_FAMILY),
        (current.logo, desired.logo, EVDEV_LEFTMETA, META_FAMILY),
        (
            current.iso_level3_shift,
            desired.altgr,
            EVDEV_RIGHTALT,
            ALTGR_FAMILY,
        ),
    ];

    for (held, wanted, press_code, family) in families {
        if held == wanted {
            continue;
        }
        let down = keyboard.pressed_keys();
        if wanted {
            let code = Keycode::from(press_code + 8);
            if !down.contains(&code) {
                inject_keycode(state, code, true);
            }
        } else {
            for evdev in family {
                let code = Keycode::from(evdev + 8);
                if down.contains(&code) {
                    inject_keycode(state, code, false);
                }
            }
        }
    }
}

/// Press or release the keycode that produces `keysym`, at its shift level.
///
/// `explicit` is the client's authoritative modifier mask. The level's
/// modifier (Shift or AltGr) is held only for the injection and the seat is
/// returned to `explicit` afterwards, so an uppercase tap does not leave Shift
/// down and a mask-only client still gets the character it asked for.
fn inject_keysym(state: &mut NescopeState, keysym: Keysym, pressed: bool, explicit: Modifiers) {
    let Some(keyboard) = state.seat.get_keyboard() else {
        return;
    };
    let found = keyboard.with_xkb_state(state, |context| {
        let xkb = context.xkb().lock().unwrap();
        // SAFETY: the keymap belongs to the locked `Xkb` state and the borrow
        // is used only inside this closure.
        let keymap = unsafe { xkb.keymap() };
        keycode_for_keysym(keymap, keysym)
    });
    let Some((keycode, level)) = found else {
        tracing::trace!(?keysym, "the host keymap produces no keycode for a keysym");
        return;
    };

    reconcile_modifiers(state, explicit.union(level));
    inject_keycode(state, keycode, pressed);
    // The level modifiers were ours for this tap; the client's mask is what
    // remains held.
    reconcile_modifiers(state, explicit);
}

/// The evdev button a wire button index names: 0 left, 1 middle, 2 right.
fn button_code(button: u8) -> Option<u32> {
    match button {
        0 => Some(WIRE_BTN_LEFT),
        1 => Some(WIRE_BTN_MIDDLE),
        2 => Some(WIRE_BTN_RIGHT),
        _ => None,
    }
}

/// Translate a USB HID keyboard usage (page 0x07) to its evdev keycode.
///
/// Physical mode sends the position the key occupies, not the symbol it
/// produces, so the host injects the same keycode whatever its layout. Usages
/// with no standard keyboard key (consumer controls, vendor pages) are
/// refused.
fn hid_usage_to_keycode(usage: u16) -> Option<u32> {
    Some(match usage {
        0x04 => 30,                                 // a
        0x05 => 48,                                 // b
        0x06 => 46,                                 // c
        0x07 => 32,                                 // d
        0x08 => 18,                                 // e
        0x09 => 33,                                 // f
        0x0a => 34,                                 // g
        0x0b => 35,                                 // h
        0x0c => 23,                                 // i
        0x0d => 36,                                 // j
        0x0e => 37,                                 // k
        0x0f => 38,                                 // l
        0x10 => 50,                                 // m
        0x11 => 49,                                 // n
        0x12 => 24,                                 // o
        0x13 => 25,                                 // p
        0x14 => 16,                                 // q
        0x15 => 19,                                 // r
        0x16 => 31,                                 // s
        0x17 => 20,                                 // t
        0x18 => 22,                                 // u
        0x19 => 47,                                 // v
        0x1a => 17,                                 // w
        0x1b => 45,                                 // x
        0x1c => 21,                                 // y
        0x1d => 44,                                 // z
        0x1e => 2,                                  // 1
        0x1f => 3,                                  // 2
        0x20 => 4,                                  // 3
        0x21 => 5,                                  // 4
        0x22 => 6,                                  // 5
        0x23 => 7,                                  // 6
        0x24 => 8,                                  // 7
        0x25 => 9,                                  // 8
        0x26 => 10,                                 // 9
        0x27 => 11,                                 // 0
        0x28 => 28,                                 // Enter
        0x29 => 1,                                  // Escape
        0x2a => 14,                                 // Backspace
        0x2b => 15,                                 // Tab
        0x2c => 57,                                 // Space
        0x2d => 12,                                 // -
        0x2e => 13,                                 // =
        0x2f => 26,                                 // [
        0x30 => 27,                                 // ]
        0x31 => 43,                                 // backslash
        0x32 => 86,                                 // non-US #
        0x33 => 39,                                 // ;
        0x34 => 40,                                 // '
        0x35 => 41,                                 // `
        0x36 => 51,                                 // ,
        0x37 => 52,                                 // .
        0x38 => 53,                                 // /
        0x39 => 58,                                 // CapsLock
        0x3a..=0x43 => 59 + (usage - 0x3a) as u32,  // F1..F10
        0x44 => 87,                                 // F11
        0x45 => 88,                                 // F12
        0x46 => 99,                                 // PrintScreen
        0x47 => 70,                                 // ScrollLock
        0x48 => 119,                                // Pause
        0x49 => 110,                                // Insert
        0x4a => 102,                                // Home
        0x4b => 104,                                // PageUp
        0x4c => 111,                                // Delete
        0x4d => 107,                                // End
        0x4e => 109,                                // PageDown
        0x4f => 106,                                // Right
        0x50 => 105,                                // Left
        0x51 => 108,                                // Down
        0x52 => 103,                                // Up
        0x53 => 69,                                 // NumLock
        0x54 => 98,                                 // KP /
        0x55 => 55,                                 // KP *
        0x56 => 74,                                 // KP -
        0x57 => 78,                                 // KP +
        0x58 => 96,                                 // KP Enter
        0x59 => 79,                                 // KP 1
        0x5a => 80,                                 // KP 2
        0x5b => 81,                                 // KP 3
        0x5c => 75,                                 // KP 4
        0x5d => 76,                                 // KP 5
        0x5e => 77,                                 // KP 6
        0x5f => 71,                                 // KP 7
        0x60 => 72,                                 // KP 8
        0x61 => 73,                                 // KP 9
        0x62 => 82,                                 // KP 0
        0x63 => 83,                                 // KP .
        0x64 => 86,                                 // non-US backslash
        0x65 => 127,                                // Application
        0x66 => 116,                                // Power
        0x67 => 117,                                // KP =
        0x68..=0x73 => 183 + (usage - 0x68) as u32, // F13..F24
        0xe0 => 29,                                 // LeftCtrl
        0xe1 => 42,                                 // LeftShift
        0xe2 => 56,                                 // LeftAlt
        0xe3 => 125,                                // LeftMeta
        0xe4 => 97,                                 // RightCtrl
        0xe5 => 54,                                 // RightShift
        0xe6 => 100,                                // RightAlt
        0xe7 => 126,                                // RightMeta
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Clamp the cursor to the output bounds.
fn clamp_cursor(state: &mut NescopeState) {
    let size = state
        .output
        .current_mode()
        .map(|m| m.size)
        .unwrap_or((state.width as i32, state.height as i32).into());
    state.cursor_position.x = state.cursor_position.x.clamp(0.0, (size.w - 1) as f64);
    state.cursor_position.y = state.cursor_position.y.clamp(0.0, (size.h - 1) as f64);
}

/// Find the focused target under the current cursor position.
pub fn surface_under(state: &NescopeState) -> Option<(KeyboardFocusTarget, Point<f64, Logical>)> {
    // Try element_under first
    if let Some((window, loc)) = state.space.element_under(state.cursor_position) {
        return Some((KeyboardFocusTarget::Window(window.clone()), loc.to_f64()));
    }

    // Fallback: use the keyboard-focused window if any window is mapped
    if let Some(w) = state.space.elements().next() {
        if let Some(geo) = state.space.element_geometry(w) {
            return Some((KeyboardFocusTarget::Window(w.clone()), geo.loc.to_f64()));
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Targeted input
// ---------------------------------------------------------------------------

/// Test-only observer for the production focus and injection path.
///
/// Records the `Window` a focus request resolved to and every keycode
/// injection, so a test can prove the target was focused *before* its keys and
/// that shifted taps held their level modifier. Nothing here exists in a
/// release build.
#[cfg(test)]
pub(crate) mod probe {
    use std::cell::RefCell;

    use smithay::desktop::Window;

    /// One observed step of the production path.
    #[derive(Debug, Clone, PartialEq)]
    pub enum Event {
        /// `focus_window` resolved and focused this window.
        Focused(Window),
        /// One keycode was injected, in evdev numbering.
        Key { keycode: u32, pressed: bool },
    }

    thread_local! {
        static EVENTS: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) };
    }

    /// Append one observed step.
    pub fn record(event: Event) {
        EVENTS.with(|events| events.borrow_mut().push(event));
    }

    /// Take everything recorded so far.
    pub fn take() -> Vec<Event> {
        EVENTS.with(|events| std::mem::take(&mut *events.borrow_mut()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{CalloopData, ClientState};
    use crate::window_ipc::CatalogPublisher;
    use calloop::EventLoop;
    use nesprotocol::v4::input::POINTER_COORDINATE_MAX;
    use smithay::input::keyboard::{Keysym, xkb};
    use smithay::reexports::wayland_server::Display;
    use smithay::utils::{Rectangle, Size};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use wayland_client::protocol::{wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_surface};
    use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
    use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

    /// Build a targeted key frame exactly as `TargetedInput::encode` lays it out:
    /// `[version][window u32][kind=0][mode][action][symbol u32][usage u16]
    /// [modifiers u16][text_present]`, then `[len u16][utf8]` when present.
    fn key_frame(
        window: u32,
        mode: u8,
        action: u8,
        symbol: u32,
        usage: u16,
        modifiers: u16,
        text: Option<&str>,
    ) -> Vec<u8> {
        let mut bytes = vec![1u8];
        bytes.extend_from_slice(&window.to_le_bytes());
        bytes.push(0); // kind key
        bytes.push(mode);
        bytes.push(action);
        bytes.extend_from_slice(&symbol.to_le_bytes());
        bytes.extend_from_slice(&usage.to_le_bytes());
        bytes.extend_from_slice(&modifiers.to_le_bytes());
        match text {
            Some(text) => {
                bytes.push(1);
                bytes.extend_from_slice(&(text.len() as u16).to_le_bytes());
                bytes.extend_from_slice(text.as_bytes());
            }
            None => bytes.push(0),
        }
        bytes
    }

    /// `[version][window u32][kind=1][x u32][y u32][kind u8][button u8][amount i32]`.
    fn pointer_frame(window: u32, x: u32, y: u32, kind: u8, button: u8, amount: i32) -> Vec<u8> {
        let mut bytes = vec![1u8];
        bytes.extend_from_slice(&window.to_le_bytes());
        bytes.push(1); // kind pointer
        bytes.extend_from_slice(&x.to_le_bytes());
        bytes.extend_from_slice(&y.to_le_bytes());
        bytes.push(kind);
        bytes.push(button);
        bytes.extend_from_slice(&amount.to_le_bytes());
        bytes
    }

    /// A headless compositor state, the same seam the state tests use: no
    /// client, no mapped window and no display of our invention.
    fn headless() -> (Display<NescopeState>, NescopeState) {
        let display: Display<NescopeState> = Display::new().expect("a wayland display");
        let event_loop: EventLoop<'static, CalloopData> =
            EventLoop::try_new().expect("an event loop");
        let (state, _input) = NescopeState::new(
            display.handle(),
            event_loop.handle(),
            640,
            480,
            60,
            false,
            None,
            CatalogPublisher::disabled(),
        );
        (display, state)
    }

    fn us_keymap() -> xkb::Keymap {
        let context = xkb::Context::new(0);
        xkb::Keymap::new_from_names(&context, "", "", "us", "", None, 0)
            .expect("the us keymap compiles")
    }

    // ── A real Wayland client for the one window ─────────────────────────
    //
    // A `Window` cannot be fabricated: Smithay builds one from a live
    // `xdg_toplevel`. This harness drives the smallest real client over a
    // socketpair (compositor + xdg-shell + seat + keyboard) so the production
    // focus and injection path runs against an actual mapped window and the
    // keyboard events can be observed on the client side. It is not a display
    // of the test's invention: the same globals and handlers nescope serves.

    /// What the client saw on its keyboard.
    #[derive(Debug, Clone, PartialEq)]
    enum ClientEvent {
        /// The seat entered the surface.
        Entered,
        /// A key event, with whether Shift was held when it arrived.
        Key {
            key: u32,
            pressed: bool,
            shift: bool,
        },
    }

    struct TestClient {
        globals: Vec<(u32, String, u32)>,
        events: Vec<ClientEvent>,
        shift_down: bool,
        keyboard: Option<wl_keyboard::WlKeyboard>,
    }

    impl TestClient {
        fn new() -> Self {
            Self {
                globals: Vec::new(),
                events: Vec::new(),
                shift_down: false,
                keyboard: None,
            }
        }
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for TestClient {
        fn event(
            state: &mut Self,
            _: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                state.globals.push((name, interface, version));
            }
        }
    }

    impl Dispatch<wl_compositor::WlCompositor, ()> for TestClient {
        fn event(
            _: &mut Self,
            _: &wl_compositor::WlCompositor,
            _: <wl_compositor::WlCompositor as Proxy>::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_surface::WlSurface, ()> for TestClient {
        fn event(
            _: &mut Self,
            _: &wl_surface::WlSurface,
            _: <wl_surface::WlSurface as Proxy>::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<wl_seat::WlSeat, ()> for TestClient {
        fn event(
            state: &mut Self,
            seat: &wl_seat::WlSeat,
            event: wl_seat::Event,
            _: &(),
            _: &Connection,
            qhandle: &QueueHandle<Self>,
        ) {
            if let wl_seat::Event::Capabilities { capabilities } = event
                && let WEnum::Value(capabilities) = capabilities
                && capabilities.contains(wl_seat::Capability::Keyboard)
                && state.keyboard.is_none()
            {
                state.keyboard = Some(seat.get_keyboard(qhandle, ()));
            }
        }
    }

    impl Dispatch<wl_keyboard::WlKeyboard, ()> for TestClient {
        fn event(
            state: &mut Self,
            _: &wl_keyboard::WlKeyboard,
            event: wl_keyboard::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wl_keyboard::Event::Enter { .. } => state.events.push(ClientEvent::Entered),
                wl_keyboard::Event::Key {
                    key,
                    state: key_state,
                    ..
                } => {
                    let pressed = matches!(key_state, WEnum::Value(wl_keyboard::KeyState::Pressed));
                    if key == EVDEV_LEFTSHIFT || key == EVDEV_RIGHTSHIFT {
                        state.shift_down = pressed;
                    }
                    state.events.push(ClientEvent::Key {
                        key,
                        pressed,
                        shift: state.shift_down,
                    });
                }
                _ => {}
            }
        }
    }

    impl Dispatch<xdg_wm_base::XdgWmBase, ()> for TestClient {
        fn event(
            _: &mut Self,
            wm_base: &xdg_wm_base::XdgWmBase,
            event: xdg_wm_base::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_wm_base::Event::Ping { serial } = event {
                wm_base.pong(serial);
            }
        }
    }

    impl Dispatch<xdg_surface::XdgSurface, ()> for TestClient {
        fn event(
            _: &mut Self,
            surface: &xdg_surface::XdgSurface,
            event: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = event {
                surface.ack_configure(serial);
            }
        }
    }

    impl Dispatch<xdg_toplevel::XdgToplevel, ()> for TestClient {
        fn event(
            _: &mut Self,
            _: &xdg_toplevel::XdgToplevel,
            _: <xdg_toplevel::XdgToplevel as Proxy>::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    /// The client end of a socketpair plus its pending protocol state.
    struct Harness {
        connection: Connection,
        queue: EventQueue<TestClient>,
        client: TestClient,
    }

    impl Harness {
        /// Flush the client's requests, let the compositor answer, then read
        /// whatever came back. Every socket is non-blocking, so this never
        /// waits for an event that is not there.
        fn exchange(&mut self, display: &mut Display<NescopeState>, state: &mut NescopeState) {
            self.connection.flush().expect("client requests flush");
            display.dispatch_clients(state).expect("server dispatch");
            display.flush_clients().expect("server reply flush");
            self.read_events();
        }

        fn read_events(&mut self) {
            if let Some(guard) = self.connection.prepare_read() {
                match guard.read() {
                    Ok(_) => {}
                    Err(wayland_client::backend::WaylandError::Io(error))
                        if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(error) => panic!("client read failed: {error}"),
                }
            }
            self.queue
                .dispatch_pending(&mut self.client)
                .expect("client events dispatch");
        }

        fn global(&self, interface: &str) -> (u32, u32) {
            self.client
                .globals
                .iter()
                .find(|(_, name, _)| name == interface)
                .map(|(name, _, version)| (*name, *version))
                .unwrap_or_else(|| panic!("the compositor advertises {interface}"))
        }
    }

    /// Map one real xdg-toplevel window through a live client.
    fn mapped_window(display: &mut Display<NescopeState>, state: &mut NescopeState) -> Harness {
        let (server_socket, client_socket) = UnixStream::pair().expect("a socketpair");
        client_socket
            .set_nonblocking(true)
            .expect("a non-blocking client socket");
        display
            .handle()
            .insert_client(
                server_socket,
                Arc::new(ClientState {
                    compositor_state: smithay::wayland::compositor::CompositorClientState::default(
                    ),
                }),
            )
            .expect("a client");

        let connection = Connection::from_socket(client_socket).expect("a client connection");
        let queue = connection.new_event_queue::<TestClient>();
        let qhandle = queue.handle();
        let mut harness = Harness {
            connection,
            queue,
            client: TestClient::new(),
        };

        let registry = harness.connection.display().get_registry(&qhandle, ());
        harness.exchange(display, state);

        let (compositor_name, compositor_version) = harness.global("wl_compositor");
        let compositor: wl_compositor::WlCompositor =
            registry.bind(compositor_name, compositor_version.min(4), &qhandle, ());
        let (wm_base_name, wm_base_version) = harness.global("xdg_wm_base");
        let wm_base: xdg_wm_base::XdgWmBase =
            registry.bind(wm_base_name, wm_base_version, &qhandle, ());
        let (seat_name, seat_version) = harness.global("wl_seat");
        let _seat: wl_seat::WlSeat = registry.bind(seat_name, seat_version.min(9), &qhandle, ());
        harness.exchange(display, state); // capabilities, then get_keyboard

        harness.exchange(display, state); // keymap for the new keyboard

        let surface = compositor.create_surface(&qhandle, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qhandle, ());
        let _toplevel = xdg_surface.get_toplevel(&qhandle, ());
        surface.commit();
        harness.exchange(display, state); // new_toplevel: map + focus
        harness.exchange(display, state); // configure ack, keymap, enter

        harness
    }

    #[test]
    fn a_targeted_key_frame_decodes_with_its_window() {
        let frame = key_frame(7, 0, 0, 0x61, 0, 0, None);
        let Some(IpcFrame::Targeted(targeted)) = decode_ipc_frame(&frame) else {
            panic!("a versioned key frame decodes as targeted");
        };
        assert_eq!(targeted.window, 7);
        match targeted.event {
            InputEvent::KeySym {
                keysym,
                pressed,
                modifiers,
            } => {
                assert_eq!(keysym, 0x61);
                assert!(pressed);
                assert_eq!(modifiers, 0);
            }
            other => panic!("a logical key decodes as KeySym, got {other:?}"),
        }
    }

    #[test]
    fn a_targeted_key_text_is_a_text_commit() {
        let frame = key_frame(7, 0, 0, 0xe9, 0, 0, Some("é"));
        let Some(IpcFrame::Targeted(targeted)) = decode_ipc_frame(&frame) else {
            panic!("a versioned key frame decodes as targeted");
        };
        match targeted.event {
            InputEvent::TextCommit(text) => assert_eq!(text, "é"),
            other => panic!("a key carrying committed text decodes as TextCommit, got {other:?}"),
        }
    }

    #[test]
    fn a_physical_key_decodes_to_its_host_keycode() {
        // USB HID usage 0x04 is the physical key at the evdev KEY_A position.
        let frame = key_frame(7, 1, 0, 0, 0x04, 0, None);
        let Some(IpcFrame::Targeted(targeted)) = decode_ipc_frame(&frame) else {
            panic!("a versioned physical key frame decodes as targeted");
        };
        match targeted.event {
            InputEvent::KeyCode {
                keycode,
                pressed: true,
            } => assert_eq!(keycode, 30),
            other => panic!("a physical key decodes as KeyCode, got {other:?}"),
        }
    }

    #[test]
    fn a_targeted_pointer_frame_decodes() {
        let frame = pointer_frame(9, 500_000, 250_000, 3, 0, -500);
        let Some(IpcFrame::Targeted(targeted)) = decode_ipc_frame(&frame) else {
            panic!("a versioned pointer frame decodes as targeted");
        };
        assert_eq!(targeted.window, 9);
        match targeted.event {
            InputEvent::TargetedPointer {
                window,
                x,
                y,
                kind,
                button,
                amount,
            } => {
                assert_eq!(window, 9);
                assert_eq!((x, y), (500_000, 250_000));
                assert_eq!(kind, nesprotocol::v4::input::PointerKind::ScrollVertical);
                assert_eq!(button, 0);
                assert_eq!(amount, -500);
            }
            other => panic!("a pointer frame decodes as TargetedPointer, got {other:?}"),
        }
    }

    #[test]
    fn an_out_of_range_pointer_is_refused() {
        let frame = pointer_frame(9, POINTER_COORDINATE_MAX + 1, 0, 0, 0, 0);
        assert!(
            decode_ipc_frame(&frame).is_none(),
            "a position past the window edge is a sender bug, not a clamped cursor"
        );
        let frame = pointer_frame(9, 0, POINTER_COORDINATE_MAX + 1, 0, 0, 0);
        assert!(decode_ipc_frame(&frame).is_none());
    }

    #[test]
    fn an_unversioned_frame_keeps_its_v2_meaning() {
        // A v2 key frame is four bytes: [type=0][down][keycode u16].
        let frame = [0u8, 1, 30, 0];
        let Some(IpcFrame::Legacy(event)) = decode_ipc_frame(&frame) else {
            panic!("the old frame is still a seat event");
        };
        assert!(matches!(event, InputEvent::KeyDown { keycode: 30 }));
    }

    #[test]
    fn a_frame_without_a_window_is_refused() {
        assert!(
            decode_ipc_frame(&key_frame(0, 0, 0, 0x61, 0, 0, None)).is_none(),
            "zero is not a window id"
        );
    }

    #[test]
    fn a_keysym_is_mapped_to_the_host_layout() {
        let keymap = us_keymap();
        let (a, level) =
            keycode_for_keysym(&keymap, Keysym::new(0x61)).expect("a is on the us layout");
        assert_eq!(a.raw(), 38, "evdev KEY_A is X11 keycode 38");
        assert!(!level.shift, "the base level needs no modifier");
        let (shift, level) =
            keycode_for_keysym(&keymap, Keysym::new(0xffe1)).expect("shift is on the us layout");
        assert_eq!(shift.raw(), 50, "evdev KEY_LEFTSHIFT is X11 keycode 50");
        assert!(!level.shift, "Shift itself is the base level of its key");
        assert!(
            keycode_for_keysym(&keymap, Keysym::new(0x1008ff00)).is_none(),
            "a symbol the layout does not produce has no keycode"
        );
    }

    #[test]
    fn a_shifted_keysym_selects_its_shift_level() {
        let keymap = us_keymap();
        let (code, level) =
            keycode_for_keysym(&keymap, Keysym::new(0x41)).expect("A is on the us layout");
        assert_eq!(code.raw(), 38, "A is the shifted level of the a key");
        assert!(level.shift, "A needs Shift held");
        assert!(!level.altgr);

        let (code, level) =
            keycode_for_keysym(&keymap, Keysym::new(0x21)).expect("! is on the us layout");
        assert_eq!(code.raw(), 10, "! is the shifted level of the 1 key");
        assert!(level.shift, "! needs Shift held");
    }

    #[test]
    fn the_explicit_modifier_mask_is_applied() {
        let (_display, mut state) = headless();
        probe::take();

        // A mask-only client holds Shift in the mask but sends no Shift key.
        process_input(
            InputEvent::KeySym {
                keysym: 0x61,
                pressed: true,
                modifiers: nesprotocol::v4::input::INPUT_MODIFIER_SHIFT,
            },
            &mut state,
        );

        let observed = probe::take();
        let shift_at = observed
            .iter()
            .position(|event| {
                matches!(
                    event,
                    probe::Event::Key {
                        keycode: 42,
                        pressed: true
                    }
                )
            })
            .expect("the mask synthesized a Shift press");
        let key_at = observed
            .iter()
            .position(|event| {
                matches!(
                    event,
                    probe::Event::Key {
                        keycode: 30,
                        pressed: true
                    }
                )
            })
            .expect("the a key was injected");
        assert!(
            shift_at < key_at,
            "Shift is held before the key it modifies is injected"
        );
        assert!(
            state
                .seat
                .get_keyboard()
                .expect("the headless seat has a keyboard")
                .modifier_state()
                .shift,
            "the explicit mask is what remains held"
        );

        // A later mask without Shift is authoritative too: Shift is released.
        process_input(
            InputEvent::KeySym {
                keysym: 0x61,
                pressed: false,
                modifiers: 0,
            },
            &mut state,
        );
        assert!(
            !state
                .seat
                .get_keyboard()
                .expect("the headless seat has a keyboard")
                .modifier_state()
                .shift,
            "a mask that omits Shift releases the stale one"
        );
    }

    #[test]
    fn a_text_commit_reaches_the_focused_surface() {
        let (mut display, mut state) = headless();
        let mut harness = mapped_window(&mut display, &mut state);

        let window = state
            .space
            .elements()
            .next()
            .cloned()
            .expect("the client's window is mapped");
        assert_eq!(
            state.window_by_id(1),
            Some(window.clone()),
            "the catalog named the window 1"
        );
        assert!(
            harness.client.events.contains(&ClientEvent::Entered),
            "the seat entered the window while mapping it"
        );

        harness.client.events.clear();
        probe::take();

        process_targeted_input(
            TargetedInput {
                window: 1,
                event: InputEvent::TextCommit("A!".into()),
            },
            &mut state,
        );
        harness.exchange(&mut display, &mut state);
        harness.read_events();

        // The production path focused the target before it injected anything.
        let observed = probe::take();
        let focus_at = observed
            .iter()
            .position(|event| matches!(event, probe::Event::Focused(focused) if *focused == window))
            .expect("focus_window ran for the target");
        let first_key = observed
            .iter()
            .position(|event| matches!(event, probe::Event::Key { .. }))
            .expect("the commit injected keys");
        assert!(
            focus_at < first_key,
            "the window was focused before the first key"
        );

        // The client saw Shift held for both uppercase/shifted characters.
        let key_shift = |wanted: u32| {
            harness.client.events.iter().find_map(|event| match event {
                ClientEvent::Key {
                    key,
                    pressed: true,
                    shift,
                } if *key == wanted => Some(*shift),
                _ => None,
            })
        };
        assert_eq!(
            key_shift(30),
            Some(true),
            "A (KEY_A) reached the surface with Shift held"
        );
        assert_eq!(
            key_shift(2),
            Some(true),
            "! (KEY_1) reached the surface with Shift held"
        );

        if let Some(enter_at) = harness
            .client
            .events
            .iter()
            .position(|event| *event == ClientEvent::Entered)
            && let Some(a_at) = harness.client.events.iter().position(|event| {
                matches!(
                    event,
                    ClientEvent::Key {
                        key: 30,
                        pressed: true,
                        ..
                    }
                )
            })
        {
            assert!(
                enter_at < a_at,
                "the surface got focus before it got the key"
            );
        }
    }

    #[test]
    fn a_text_tap_release_is_skipped() {
        // The press was committed as text; the release has no key to release.
        let frame = key_frame(7, 0, 1, 0xe9, 0, 0, Some("é"));
        assert!(
            matches!(decode_ipc_frame(&frame), Some(IpcFrame::Ignored)),
            "a text tap's release is a well-formed frame with nothing to inject"
        );
    }

    #[test]
    fn a_physical_commit_is_text_too() {
        // A physical key that carries a commit is an IME event, not a position.
        let frame = key_frame(7, 1, 0, 0, 0x04, 0, Some("é"));
        let Some(IpcFrame::Targeted(targeted)) = decode_ipc_frame(&frame) else {
            panic!("a physical commit decodes as targeted");
        };
        assert!(matches!(targeted.event, InputEvent::TextCommit(text) if text == "é"));
    }

    #[test]
    fn a_v2_mouse_move_stays_legacy() {
        // Five bytes starting with 1 is a v2 mouse move, not a targeted header.
        let mut frame = vec![1u8];
        frame.extend_from_slice(&10i16.to_le_bytes());
        frame.extend_from_slice(&(-1i16).to_le_bytes());
        let Some(IpcFrame::Legacy(InputEvent::MouseMoveRelative { dx, dy })) =
            decode_ipc_frame(&frame)
        else {
            panic!("a five-byte move keeps its v2 meaning");
        };
        assert_eq!((dx, dy), (10.0, -1.0));
    }

    #[test]
    fn an_absolute_pointer_position_is_scaled_into_its_window() {
        let window = Rectangle::new(Point::from((100, 50)), Size::from((800, 600)));
        let middle = pointer_in_window(window, 500_000, 250_000).expect("inside the window");
        assert_eq!((middle.x, middle.y), (500.0, 200.0));
        let corner = pointer_in_window(window, 1_000_000, 1_000_000).expect("the last pixel");
        assert_eq!((corner.x, corner.y), (899.0, 649.0));
    }

    #[test]
    fn a_target_for_a_missing_window_is_refused() {
        let (_display, mut state) = headless();
        assert!(!focus_window(&mut state, 42), "no such window is mapped");
        process_targeted_input(
            TargetedInput {
                window: 42,
                event: InputEvent::KeySym {
                    keysym: 0x61,
                    pressed: true,
                    modifiers: 0,
                },
            },
            &mut state,
        );
        assert!(
            state
                .seat
                .get_keyboard()
                .expect("the headless seat has a keyboard")
                .current_focus()
                .is_none(),
            "a refused target focuses nothing and injects nothing"
        );
    }

    #[test]
    fn a_release_for_a_closed_window_still_reaches_the_seat() {
        let (_display, mut state) = headless();
        probe::take();

        // The window vanished after its key went down. The release must still
        // be injected: the seat has no focus target to resolve and needs none.
        process_targeted_input(
            TargetedInput {
                window: 42,
                event: InputEvent::KeySym {
                    keysym: 0x61,
                    pressed: false,
                    modifiers: 0,
                },
            },
            &mut state,
        );

        let observed = probe::take();
        assert!(
            observed.contains(&probe::Event::Key {
                keycode: 30,
                pressed: false,
            }),
            "a logical key-up for a closed window is injected, got {observed:?}"
        );
        assert!(
            !observed
                .iter()
                .any(|event| matches!(event, probe::Event::Focused(_))),
            "a release does not acquire focus for a window that is gone"
        );

        // A physical key-up is the same: no focus, no window lookup.
        probe::take();
        process_targeted_input(
            TargetedInput {
                window: 42,
                event: InputEvent::KeyCode {
                    keycode: 30,
                    pressed: false,
                },
            },
            &mut state,
        );
        let observed = probe::take();
        assert!(
            observed.contains(&probe::Event::Key {
                keycode: 30,
                pressed: false,
            }),
            "a physical key-up for a closed window is injected, got {observed:?}"
        );
        assert!(
            state
                .seat
                .get_keyboard()
                .expect("the headless seat has a keyboard")
                .current_focus()
                .is_none(),
            "injecting the release did not focus anything"
        );
    }

    #[test]
    fn a_release_for_a_live_target_focuses_it_first() {
        let (mut display, mut state) = headless();
        let _harness = mapped_window(&mut display, &mut state);
        let window = state
            .space
            .elements()
            .next()
            .cloned()
            .expect("the client's window is mapped");

        probe::take();
        process_targeted_input(
            TargetedInput {
                window: 1,
                event: InputEvent::KeySym {
                    keysym: 0x61,
                    pressed: false,
                    modifiers: 0,
                },
            },
            &mut state,
        );

        let observed = probe::take();
        let focus_at = observed
            .iter()
            .position(|event| matches!(event, probe::Event::Focused(focused) if *focused == window))
            .expect("a live release target is focused");
        let key_at = observed
            .iter()
            .position(|event| {
                matches!(
                    event,
                    probe::Event::Key {
                        keycode: 30,
                        pressed: false
                    }
                )
            })
            .expect("the release was injected");
        assert!(
            focus_at < key_at,
            "the up lands on the target that received the press, not another window"
        );
    }

    #[test]
    fn a_targeted_key_focuses_its_window_before_injection() {
        let (mut display, mut state) = headless();
        let _harness = mapped_window(&mut display, &mut state);
        let window = state
            .space
            .elements()
            .next()
            .cloned()
            .expect("the client's window is mapped");

        probe::take();
        process_targeted_input(
            TargetedInput {
                window: 1,
                event: InputEvent::KeySym {
                    keysym: 0x61,
                    pressed: true,
                    modifiers: 0,
                },
            },
            &mut state,
        );

        let observed = probe::take();
        let focus_at = observed
            .iter()
            .position(|event| matches!(event, probe::Event::Focused(focused) if *focused == window))
            .expect("the production path focused the target");
        let key_at = observed
            .iter()
            .position(|event| {
                matches!(
                    event,
                    probe::Event::Key {
                        keycode: 30,
                        pressed: true
                    }
                )
            })
            .expect("the key was injected");
        assert!(
            focus_at < key_at,
            "focus_window ran before the key, not the other way round"
        );
    }
}
