# v4 Plan 3B — input, focus and control leases

> **Status:** design proposal for review. The control model, handoff rules and
> key encoding below are accepted decisions; no implementation task starts
> until this document is reviewed.

**Goal:** a v4 client can drive a selected host window with keyboard, pointer,
buttons and scroll; several clients can watch the same window without being
able to act accidentally; and a client on Linux, Windows or macOS produces the
same logical input on the host.

**Non-goals for 3B:** clipboard, file transfer, audio, touch, gamepad
implementation, multiple independent host pointers, and a client-side IME
composition UI beyond committing composed text.

## Decisions

1. **Viewer by default.** A new connection has no input authority. It may
   request control of a window; it cannot type or click until granted.
2. **Control is a lease per host window.** Each host window has at most one
   controller. A client can hold leases on several windows and be a viewer on
   others. Two clients can control two different windows concurrently.
3. **Handoff is approved by the current controller.** A viewer sends a
   request; the host relays it to the controller; the controller accepts or
   declines. If the window has no controller, the first request is granted
   after a short grace period. Disconnect, crash or idle timeout releases the
   lease and releases every key and button held by that controller. The idle
   lease is 15 minutes of no controller input by default (configurable on the
   host); an unanswered request expires after 15 seconds and the requester is
   told with `ControlRejected`.
4. **Keyboard and pointer share one physical pointer and one keyboard.** There
   is no second host pointer. In explicit mode, non-controller input is
   dropped with an `InputRejected` status, never silently applied. Pointer
   control is claimed on button-down and held until all buttons are released,
   so a drag cannot be stolen mid-gesture.
5. **Gamepads are per client and ungated by the lease.** They are separate
   virtual devices, never merged into the shared keyboard/pointer. 3B reserves
   the protocol shape but does not implement gamepad injection.
6. **Two key modes, negotiated per connection.**
   - `logical` (desktop default): the client resolves its own layout, dead
     keys and IME to XKB keysyms plus committed text; the host injects the
     symbol or text, not a physical position.
   - `physical` (games): the client sends portable USB HID usage codes plus
     modifiers. WASD stays in the same physical place on every OS.
7. **Releases are reliable.** Key-up, button-up and lease release travel on the
   reliable control stream. Pointer motion may be coalesced; it may never
   delay a release behind it.

## Wire

All input is on the existing v4 control stream; no input payload goes on a
datagram and no media is placed on the control stream.

```text
InputHello {
    modes: logical | physical,
    capabilities: text, ime_commit, scroll, absolute_pointer,
    client_layout: free-form tag for diagnostics only,
}

ControlRequest { window: WindowId }
ControlRequested { window, request_id, requester_label }
ControlDecision { request_id, accept: bool }
ControlGranted { window, controller_label, lease: u64 }
ControlReleased { window, reason: released | timeout | disconnect | revoked }
ControlRejected { window, request_id, reason: busy | declined | not_controller | stale | timeout | drag_held }

KeyEvent {
    window: WindowId,
    mode: logical | physical,
    action: down | up | repeat,
    symbol: u32,          // XKB keysym in logical mode
    usage: u16,           // HID usage in physical mode
    modifiers: u16,       // shift/ctrl/alt/logo/caps/num
    text: Option<String>, // committed text; empty for non-text keys
}

PointerEvent {
    window: WindowId,
    position: (f64, f64), // normalized 0..1 inside the host window
    kind: motion | button_down | button_up | scroll_v | scroll_h,
    button: u8,
    amount: f64,
}

InputRejected { window, reason: not_controller | no_lease | stale_lease }
```

- `KeyEvent.text` carries an IME/dead-key commit. The host injects text where
  the target supports it; otherwise it falls back to a Unicode keysym.
- `PointerEvent` motion is sent at the client's frame cadence, coalesced to the
  latest position. Button-up is never coalesced and is sent even if the
  connection is otherwise backing off.
- Repeats are client-generated with `action: repeat`; the host does not run a
  second repeat clock, so the client's keyboard settings govern.
- The host validates the lease on every event. A stale lease is rejected, not
  applied to whatever window happens to be focused.

## Host

`neshub` owns the lease table; `nescope` owns the seat.

- Each connection has a control-lease record per `WindowId`. Only the holder’s
  input passes. A request for a leased window is relayed to the holder; the
  holder’s decision is returned to the requester.
- No controller after the grace period: first request wins. A controller that
  disconnects, goes idle past the lease timeout, or whose stream ends loses the
  lease and all held keys/buttons are released on the host.
- The host tracks pressed keys and buttons **per connection**, not just in the
  seat. A disconnect releases only that connection’s held state; it cannot
  release a key another client holds.
- Input reaches `nescope` through the existing input IPC, extended with a
  target `WindowId` and absolute coordinates. `nescope` focuses that window and
  injects into the seat. If the window is gone, the event is refused and the
  client sees `InputRejected`.
- The host broadcasts pointer presence — client label, window, normalized
  position, buttons — to viewers of the same window. Presence is opaque to the
  host; it neither renders cursors nor uses them for routing.

## Client

- `nesvideo` captures input only while its native window has focus and it holds
  the lease. Being a viewer captures nothing and shows a “Request control”
  affordance.
- `Ctrl+Shift+D` opens the control menu: request/release, show current
  controller, toggle remote-cursor rendering. The menu is local UI; it never
  sends input to the host.
- Remote cursors are drawn only for clients presenting the same host window.
  Cursors from a different window are not drawn into this one.
- Logical mode uses the client’s XKB layout for keysyms and its IME for text
  commits. Physical mode maps native events to USB HID usages. Both modes send
  the same lease and pointer messages.
- On focus loss, disconnect or lease release, the client releases all held
  keys/buttons before giving up the lease.

## Acceptance

- Two clients on one window: both start as viewers; a click or key before a
  grant produces `InputRejected` and changes nothing.
- Controller accepts a request; the requester can type and click; the previous
  controller becomes a viewer and its held keys are released.
- Controller disconnect, crash and idle timeout each release the lease and all
  held keys/buttons; the window returns to no controller.
- Two controllers on two different windows can type concurrently; a drag in one
  window is not stolen by the other.
- Button-down claims the pointer until button-up; a second client’s drag during
  that interval is rejected.
- Logical mode: AZERTY client on a QWERTY host types the labelled characters;
  Ctrl+C follows the client’s labelled C. Physical mode: WASD stays in the same
  physical position on QWERTY, AZERTY and a macOS client mapping.
- IME/dead-key commit arrives as text, not as fabricated key sequences.
- A held key from client A survives client B’s disconnect; client A’s own
  disconnect releases it.
- Unit coverage for both key modes, lease state machine, per-connection key
  ownership and stale-lease rejection. Live acceptance with nescope +
  alacritty for controller handoff and typing.

## Estimate

About 8–10 tasks: protocol + client key mapping, host lease state machine,
nescope targeted injection, client capture/menu, presence relay and virtual
cursors, text/IME, acceptance. The cross-platform mapping and lease state
machine are the two tasks that need the most care.
