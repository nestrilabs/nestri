# v4 Plan 3B acceptance — two clients, one window

This is the operational runbook and the recorded run for Plan 3B: control
leases, targeted input, the local control menu, drag ownership, logical and
physical key modes, and remote cursor presence. Two `nesvideo --window 1`
clients present the same host window from one `neshub`; `nescope` hosts
`alacritty` and injects the accepted input into it.

- Base: `6d51005` (Plan 3B Tasks 1–9)
- Task 10 CLI: `--input-mode logical|physical` (default `logical`)
- Recorded: 2026-12-04, AMD Radeon RX 9060 XT (RADV), live Wayland session
- The acceptance commit is the one that adds this file:
  `git log -1 --format=%H -- docs/v4-plan3b-acceptance.md`

## Topology

A single desktop can focus only one client window. A focused window that loses
focus releases its lease (holding input across an unfocused window would leave
keys down on the host), so a controller-approved handoff cannot be driven with
two windows on one display: focusing the second client releases the first.

To exercise the real handoff, client A ran on the desktop's Xwayland (`:0`) and
client B ran inside a second headless `nescope` (`:10`, Wayland socket
`task3b10B`). Both clients dial the same `neshub` and subscribe to the same
catalog window (`id=1`). Each client has its own focus, so A remains the
controller while B asks, and A can answer `G`.

```sh
BASE=/tmp/task3b-10
mkdir -p "$BASE/run" && chmod 700 "$BASE/run"

XDG_RUNTIME_DIR="$BASE/run" ./target/debug/neshub --v4 --relay none \
  --input-ipc "$BASE/input.sock" \
  --window-ipc "$BASE/window.sock" --video-ipc "$BASE/video.sock" \
  >"$BASE/neshub.log" 2>&1 &
TICKET=$(grep -o 'nestri:[^ ]*' "$BASE/neshub.log" | head -1)

# neshub's input listener serves one peer; the acceptance tee sits between.
python3 /tmp/task3b-10/proxy.py "$BASE/input.sock" "$BASE/input-proxy.sock" &
sleep 0.3

# Display A: the acceptance compositor and alacritty.
XDG_RUNTIME_DIR="$BASE/run" ./target/debug/nescope \
  --socket task3b10-wayland --width 1920 --height 1080 \
  --render-device /dev/dri/renderD128 \
  --input-ipc "$BASE/input-proxy.sock" \
  --window-ipc "$BASE/window.sock" --xwayland --x-display 9 \
  >"$BASE/nescope.log" 2>&1 &
XDG_RUNTIME_DIR="$BASE/run" WAYLAND_DISPLAY=task3b10-wayland \
  alacritty -e bash -c 'while :; do date +%T.%N; if read -t 0.4 line; then
    echo "TYPED:$line"; echo "TYPED:$line" >> /tmp/task3b-10/typed.log; fi; done' \
  >"$BASE/alacritty.log" 2>&1 &

# Display B: a second compositor, no catalog publishing, for the second client.
XDG_RUNTIME_DIR="$BASE/run" ./target/debug/nescope \
  --socket task3b10B --width 1920 --height 1080 \
  --render-device /dev/dri/renderD128 \
  --input-ipc "$BASE/noinputB.sock" --window-ipc "$BASE/nowindowB.sock" \
  --xwayland --x-display 10 >"$BASE/nescopeB.log" 2>&1 &

# Client A: X11 on :0, with Xwayland's keymap set to French (AZERTY).
DISPLAY=:0 setxkbmap -layout fr
env -u WAYLAND_DISPLAY DISPLAY=:0 DISABLE_NESCAPTURE=1 \
  ./target/debug/nesvideo --v4 --ticket "$TICKET" --window 1 \
  --input-mode logical >"$BASE/clientA.log" 2>&1 &

# Client B: X11 on :10 (QWERTY Xwayland), same host window.
env -u WAYLAND_DISPLAY DISPLAY=:10 DISABLE_NESCAPTURE=1 \
  ./target/debug/nesvideo --v4 --ticket "$TICKET" --window 1 \
  --input-mode logical >"$BASE/clientB.log" 2>&1 &
```

`--window 1` is the catalog entry `id=1 title="Alacritty" app=Alacritty
role=Regular size=900x695 primary=true ... sources=0x01` printed by
`nesvideo --list-windows`.

Input was driven with two throwaway tools outside the repository:

- `xdowin.c` — finds an X11 window by `_NET_WM_PID`, focuses it and injects
  XTEST keycodes/buttons/motion. Used for both displays; the keycodes are
  physical X keycodes, so keycode 25 is the US-W/AZERTY-Z position.
- `proxy.py` — a one-peer tee on `neshub`'s input socket. `neshub`'s input
  listener serves one peer at a time, so `nescope` dialled the proxy; the proxy
  forwarded both directions and logged every hub→nescope frame as JSON
  (`frames.jsonl`). The frame format is
  `[version=1][window u32][kind][mode/action/symbol/usage/mods/text]`.

Raw evidence is in `/tmp/task3b-10/`: `frames.jsonl`, `clientA.log`,
`clientB.log`, `neshub.log`, `nescope.log`, `cursor_*.png`, `typed.log`,
`viewer_rejection.txt`, `killA.time`, `workspace-test.log`,
`nesvideo-test.log`, `workspace-check.log`. Frame numbers below are 1-based
lines of `frames.jsonl`.

## Recorded run

### Both clients start as viewers

Both clients logged `v4 window selected window=1` and `v4 stream assigned`,
with no grant before either client's first request. A key sent to A before any request produced no
targeted frame and no host text:

```
$ # A is a viewer; send physical keycode 25 (AZERTY Z / US W)
viewer_key frames_added=0 typed_added=0
```

The same key later, while A controlled the window, produced frames 1–2 (logical
`symbol=0x007a`, `usage=0`) and the host alacritty printed `z`. The first
client's log was overwritten by a restart, so the lease-1 grant itself is
inferred from B's `lease=2` and the frames; it is not directly logged.

```
{"window":1,"kind":"key","mode":"logical","action":"down","symbol":122,"symbol_hex":"0x007a","usage":0,...}
{"window":1,"kind":"key","mode":"logical","action":"up","symbol":122,...}
TYPED:z
```

### Request, grant, release

First request with no controller (three-second grace):

```
A clientA.log 19:58:15.122  requesting control window=1 request_id=1
A clientA.log 19:58:17.780  control granted window=1 lease=4
```

Voluntary release while controller:

```
A clientA.log 19:59:01.657  released control window=1
A clientA.log 19:59:01.697  the lease ended; released held input and returned to viewer window=1 reason=1
```

### Controller-approved handoff

```
A clientA.log 19:59:51.108  requesting control window=1 request_id=2
A clientA.log 19:59:53.787  control granted window=1 lease=5
B clientB.log 20:00:12.908  requesting control window=1 request_id=2
A clientA.log 20:00:12.920  control requested; the menu now offers grant or decline window=1 request_id=6 requester="another client"
A clientA.log 20:00:17.299  answered a control request window=1 request_id=6 accept=true
A clientA.log 20:00:17.325  the lease ended; released held input and returned to viewer window=1 reason=1
B clientB.log 20:00:17.325  control granted window=1 lease=6
```

B then typed into alacritty; frames 50–51 are `mode=logical symbol=0x0077`
(`w`), `usage=0`, and the host printed `TYPED:w`. A key sent to A while A was a
viewer immediately afterwards added zero frames (`frames_added=0`).

### Controller disconnect releases held keys and buttons

A held lease 3, then held Shift and pointer button 1 (frames 15 and 17:
`logical down symbol=0xffe1`, then `pointer button_down` at 500000,500000).
The client was killed with `SIGKILL` (epoch `1796414238.208`). The host's QUIC
connection noticed the loss about 30.1 seconds later and emitted exactly the
synthetic releases for that connection:

```
frames 18  key     logical up   symbol=0xffe1 (Shift_L)
frames 19  pointer button_up    x=500000 y=500000 button=0
released after 30.1s
neshub.log 19:57:48.264  v4 control stream read failed: connection lost client=10
```

No other client's state was changed. The delay is the transport's idle
detection, not a missed release.

### Drag ownership

While B was controller it held pointer button 1; frames 13–14 are B's
`button_down`/`button_up` drag. The host's `DragHeld` refusal of an *accept*
while the controller still holds a button is not reachable through the
`nesvideo` UI: `ControlUi::resolve_request` releases held input before it sends
`ControlDecision`, so the host sees the button-up first and grants. The host
policy is covered by the unit test
`a_handoff_is_refused_while_the_controller_holds_a_button`.

The live "second client drags during the first drag" step is **BLOCKED**: the
run did not save a `frames_added` measurement for A pressing while B's button
was still down. The client-side viewer drop is code-enforced
(`multi/input.rs` returns `Dropped` when `!is_controller`) and unit-tested; it
is not claimed as a live pass here.

### Logical AZERTY on a QWERTY host

Client A's Xwayland keymap was French (`DISPLAY=:0 setxkbmap -query` →
`layout: fr`); the host `nescope` injects into a US keymap. Physical X keycode
25 is the key labelled `Z` on AZERTY and `W` on QWERTY.

- Logical mode frame 1: `mode=logical symbol=0x007a (z) usage=0`. Host output:
  `TYPED:z`.
- Physical mode frame 20: same keycode, `mode=physical symbol=0 usage=0x1a
  (KeyW)`. Host output: `TYPED:w`.

The mode is the client's CLI choice; the host does not rewrite it.

### Physical WASD

Client A was restarted with `--input-mode physical` and held lease 4. Sending
the physical positions W, A, S, D produced frames 32–39 with usages
`0x1a, 0x04, 0x16, 0x07`, all `mode=physical`, `symbol=0`. The host typed them
in the same order (`TYPED:wasd`, frames 32–39 plus Enter 40–41; `TYPED:was`
was the earlier partial attempt; frame 42's `W` printed `w` after the
terminal's line timeout). While the
control menu was open, `D` was consumed as the menu's *Decline* action and is
absent from the first sequence — closing the menu with the chord and resending
produced the complete `0x1a,0x04,0x16,0x07` set.

### Remote cursor presence and toggle

`clientA.log` received B's presence while both watched window 1:

```
DEBUG nesvideo: remote cursor presence connection=8 x=434815 y=450000 removed=false
```

A screenshot of A's picture at that position shows a blue circular marker with
the label `#8` (`/tmp/task3b-10/cur3_show.png`, crop `crop3_show.png`). Pressing
`H` in A's open control menu redrew the same picture without the marker
(`cur3_hide.png`, crop `crop3_hide.png`); the named 480×360 crops differ on
5616 pixels at max-channel >16 (4400 at >64), and the hidden crop is uniform
background. `cur2_show.png` is the earlier capture, not this one. Pressing `H` again
brought the marker back from the stored presence, with no new message needed.

## Suite totals

```
$ cargo test --workspace
43 test-result suites: 1481 passed; 0 failed; 29 ignored; 0 measured (recorded run)

final fix-wave suite: 1493 passed; 0 failed; 29 ignored

$ cargo check --workspace --all-targets
EXIT 0 (pre-existing warnings only)

$ cargo fmt -p nescope -p neshub -p nesvideo -p nesclient -p nesprotocol -- --check
EXIT 0

$ git diff --check
EXIT 0
```

The ignored tests are the existing live/GPU gates (for example
`cargo test -p neshub v4::two_window_tests -- --ignored`); this run did not add
ignored tests.

## Blocked steps

- **Full IME text input** — BLOCKED / partial. The client enables IME on the
  v4 window, routes `WindowEvent::Ime(Commit(_))` through `ControlUi` as a
  text-carrying key event, and suppresses raw key forwarding while a non-empty
  preedit is being composed, so the character is not delivered once as a key
  and again as a commit. But
  nescope has no text-input manager: `InputEvent::TextCommit` maps each character
  to a Unicode keysym and looks for that keysym on the **host** keymap
  (`keycode_for_keysym`). A character the host keymap cannot produce is refused
  and traced as `the host keymap produces no keycode for a keysym`; it is not
  delivered by another path. So the wiring is live for characters the host
  layout covers, but this is not full IME text support and no CJK/live IME pass
  is claimed. A future fix needs a text-input protocol or virtual-keyboard path
  on the host, not a keysym search.
- **Live `DragHeld` refusal through the UI** — BLOCKED for the reason above:
  the client releases the drag before sending the decision, so the host grants.
  The host refusal itself is unit-tested; it is not claimed as a live pass.
- **Live second-client drag during the first drag** — BLOCKED: the run did not
  save a `frames_added` measurement for the concurrent attempt. The viewer
  drop is code-enforced and unit-tested, not claimed live here.
- **Controller idle timeout** — unit-tested by
  `an_idle_controller_loses_its_lease_and_held_inputs`; the live run exercised
  disconnect, not the 15-minute idle path.
- **Two controllers on one window** — not applicable: the protocol allows one
  controller per window. Held-input isolation between connections is covered
  by `input_lease`'s disconnect tests and by the live disconnect release.
