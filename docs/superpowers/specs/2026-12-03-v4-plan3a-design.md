# v4 Plan 3A — Multi-window presentation and multi-client isolation

> **Status:** design proposal for review. No implementation task starts until
> the two transport/presentation decisions below are accepted.
>
> This document is a planning artifact, not an executable task plan. Once the
> decisions are settled, the task sketch becomes a normal
> `docs/superpowers/plans/YYYY-MM-DD-*.md` plan with TDD steps.

**Goal:** one client process presents several remote windows from one host, and
one host serves several client connections without one client's session,
refusal, resize or disconnect changing another client's stream.

**Non-goals for 3A:** keyboard/mouse input, audio, dynamic FEC, the measured
rate controller, multi-layer-process command targeting, per-client layer
encode isolation, and host-side window layout.

## Current state

These are facts of the branch at `6248fd2`, not assumptions:

- `nessession::HostSession` already keys sessions by `(ClientId, window,
  codec, profile)` and owns multiple clients (`clients`, `sessions`,
  `keyed`), but the transport does not use that ability.
- `V4Server::run` (`apps/neshub/src/v4/host.rs`) serves exactly one connection
  at a time. A second connection is closed with `CLOSE_BUSY` and
  `one client at a time`.
- `serve_connection` uses the constant `V4_CLIENT = 1` for every connection.
- `V4Output::Close { code, reason }` names no client, because only one client
  exists today.
- The host has one event channel. While one connection is served, that
  connection's loop also drains compositor and layer events; there is no
  owner task that can route outputs to several connections.
- `ClientProfile` is fixed per v4 connection and is sent once in `Hello`. A
  connection therefore has one picture size, codec, fps and bitrate. It cannot
  subscribe two windows with different picture sizes under the current wire.
- `ClientSession` already tracks a set of selected windows and multiple
  subscriptions/streams, but every subscription uses that one profile.
- `nesvideo --v4` discovers the catalog, chooses one `WindowId`, opens one
  streaming connection and presents one `NestriApp` window with one decoder.
- The 2B2 layer path shares one encoded stream per layer window across all
  sessions on that window; per-client bitrate/encode isolation is explicitly
  not implemented.

## Decisions for review

### D1 — Multi-window transport

**Recommended: one v4 connection per presented window.**

The client process opens one catalog connection plus N streaming connections,
one per selected remote window. Each connection keeps its own `ClientProfile`
that matches that window's committed picture, and its own decoder. A
`WindowChanged` on one connection cannot change another window's profile.
This needs no v4 wire change.

Consequences:

- One user process appears to the host as several `ClientId`s. That is honest:
  each connection is an independently accountable session, and it is exactly
  what the multi-client work must isolate.
- The host must accept several connections and route outputs by client.
- The catalog connection stays open but subscribes to nothing; each streaming
  connection also receives the catalog replay, so a catalog connection loss
  does not strand an already-presented window.
- Opening a new remote window means opening one more connection, not changing
  an existing profile.

**Alternative A: one connection per client, profile per subscription.**
Add a profile to `Subscribe`, make `ClientSession` store per-window profiles,
and let one connection demux several streams. One connection is more elegant
and one client is one identity, but it changes the v4 wire, `Hello`,
`ClientSession`, `HostSession` keying and every host refusal path. It is a
larger 3A.

**Alternative B: one connection per client, all windows at one profile.**
No wire change, but it cannot present windows of different committed sizes
without resize/transcode, which the host forbids. Rejected.

**Decision requested:** accept D1, or choose Alternative A.

### D2 — Presentation surface

**Recommended: one native OS window per remote window.**

Each remote window gets its own `winit` window, wgpu surface, decoder and
`V4Client` connection. The client chooses initial placement (cascade from the
primary window, clamped to the monitor work area) and remembers it by remote
window id for the process lifetime. Closing the native window closes that
connection and leaves the others alone.

This matches “the client owns native window placement”, makes per-window
resize natural, and keeps one decoder per picture. It is more client code than
a tiled workspace.

**Alternative: one client window with a tiled grid of remote windows.**
One winit surface and one renderer with N video textures; simpler window
management and one logical focus, but the client is now a layout authority and
per-window fullscreen/native placement is second-class.

**Decision requested:** accept one native window per remote window, or choose
the tiled workspace.

### D3 — Host multi-client actor

**Recommended: one host owner task and per-connection I/O tasks.**

- `V4Server::run` owns `V4Host` and the single `V4Event` receiver.
- The accept loop allocates a fresh `ClientId` per accepted connection and
  spawns one connection task for that client.
- A connection task owns its QUIC connection, reads control frames and sends
  `V4Event::Control { client, bytes }` to the owner; it writes only outputs
  whose `client` matches its id to its control stream and media path.
- The owner task is the only caller of `V4Host::handle`, so `HostSession`,
  `SourceMap`, frame store and layer bindings stay single-threaded.
- `V4Output::Close` gains a `client` field. A close for client A is written
  to A's connection; it never closes B.
- `V4Event::ClientGone(client)` remains the only cleanup trigger; the owner
  removes only that client's sessions and requests.
- On owner shutdown, every connection task is aborted and the endpoint is
  closed.

This preserves the current testable `V4Host` seam: all decisions remain
inputs → outputs. Only the transport fan-out is new.

### D4 — Layer behavior with several clients

**Recommended for 3A:** accept the shared layer encode, but isolate the
sessions around it.

Every session on the same layer window reads the same published slot and
packetizes its own copy; a client's lower bitrate does not change the layer's
encoder. That is a documented 2B2 limitation. 3A must still guarantee that
one client's subscribe, refusal, disconnect or source switch does not alter
another client's session or binding.

If the owner wants per-client layer bitrate in 3A, that requires the raw
DMA-BUF handoff or a layer-side per-client encode and is a separate design.

### D5 — Catalog and window lifecycle

**Recommended:** one catalog-only connection per client process, plus one
streaming connection per presented window.

- The catalog connection says `Hello`, subscribes to nothing, and keeps the
  catalog/presence events current. It uses the existing `ClientSession`
  catalog handling.
- Each streaming connection says `Hello` with the selected window's profile,
  selects exactly that window, and presents its media.
- A `WindowOpened` on the catalog connection opens a new presenter and a new
  streaming connection if the user asked to present new windows.
- A `WindowClosed` closes that presenter and its connection; other windows
  are untouched.
- A catalog connection failure does not stop existing streams; a streaming
  connection failure marks only that window disconnected and retries that
  window.

This avoids making one window's profile the client's global identity and
keeps catalog discovery separate from media sessions.

## Architecture

```text
nescope ── window IPC ── neshub V4Server owner task ── per-client output queues
                              │
                              ├── connection A (ClientId 1) ── remote window 4
                              ├── connection B (ClientId 2) ── remote window 7
                              └── connection C (ClientId 3) ── catalog only

nesvideo process
  ├── catalog controller ── connection C ── catalog/presence
  ├── presenter(window 4) ── connection A ── decoder A ── native window 4
  └── presenter(window 7) ── connection B ── decoder B ── native window 7
```

The host owner task is the only owner of `V4Host`. Each connection task owns
its socket and queue. The client has one presenter per remote window, each
owning one decoder and one connection.

## Failure modes and review focus

1. **Client A disconnects while B is mid-stream.** B's session, request,
   frame store entry and layer binding must survive; A's `ClientGone` must
   cancel only A's windows.
2. **A second client subscribes to the same window.** Each gets its own
   session and stream id; one refusal or bitrate request must not touch the
   other. Layer sessions share bytes but not session state.
3. **A client presents two windows of different sizes.** Each connection has
   the matching profile; no window may be encoded or decoded at the other's
   geometry.
4. **A window closes while its presenter is open.** That presenter closes,
   its connection ends, the owner retires only that client's subscriptions,
   and other presenters stay live.
5. **The catalog connection dies.** Existing presenters keep streaming; new
   window discovery stops and is reported, rather than all windows dying.
6. **A source switch on one window.** Only that window's connection sees the
   refusal/`WindowChanged`/re-subscribe; other windows get no catalog or
   media change.
7. **A client retries a refused subscribe.** The refresh request is per
   client/window and cannot multiply across clients.
8. **The host reaches its encoder budget.** One client's refusal is routed
   to that client only; another client's existing session is untouched.

## Task sketch

The executable plan is `docs/superpowers/plans/2026-12-03-v4-plan3a.md`. It
refines this sketch into 12 tasks; the presenter runtime, placement and CLI
selection are separate deliverables there. Each task is one independently
reviewable deliverable.

### 3A.1 Host connection registry and output routing
Assign one `ClientId` per accepted connection; replace `CLOSE_BUSY` with
concurrent connection tasks; add `client` to `V4Output::Close`; route control,
media and close outputs to the right connection. Tests: two connections, one
close, outputs never cross.

### 3A.2 Host owner loop for events and compositor messages
Move `V4Host` and the event receiver into one owner loop fed by per-connection
senders; keep window IPC and retry ticks in that loop. Tests: compositor event
while two clients are connected reaches both catalog mirrors, media goes only
to the addressed client.

### 3A.3 Per-client session isolation
Prove two clients on different windows, then the same window, keep separate
sessions, stream ids, requests and frame-store consumers. Tests: one client
leaves; the other keeps its session and request; a refusal reaches only the
requester.

### 3A.4 Catalog connection
Add a catalog-only `V4Client` mode that says hello, consumes the catalog and
presence events, and never subscribes. Tests: catalog updates after the
initial snapshot, no subscribe emitted, clean close.

### 3A.5 Presenter registry and window fan-out
Turn `nesvideo`'s single `NestriApp`/`V4SessionHandle` into a registry of
presenters keyed by remote `WindowId`; each presenter owns one connection,
profile and decoder. Tests: two presenters with different sizes; close one;
the other keeps decoding.

### 3A.6 Native window and renderer per presenter
Create one `winit` window/surface/decoder per presenter, with initial cascade
placement clamped to the monitor work area and a remembered position per id.
Tests: geometry placement is pure and unit-testable; a surface/decoder error
closes only its presenter.

### 3A.7 Catalog-driven open/close
On the catalog connection, open a presenter for a newly opened window when the
user's presentation policy says so, and close it on `WindowClosed`; a
streaming connection failure marks only that presenter disconnected and
retries it. Tests: open two, close one, re-open one; no cross-window state.

### 3A.8 Source switch per presenter
Reuse the 2B2 switch rules inside each presenter. Tests: switch one window
compositor→layer→compositor while the other keeps receiving; each presenter
gets one refusal, one cancel and one re-subscribe; no shared stream id.

### 3A.9 Acceptance
Real nescope + two real clients (vkcube and Alacritty), one neshub host,
two neshub clients (one per window) plus a third client on the same window.
Record ids, profiles, streams, frame counts, disconnects and source switches.
Mark BLOCKED rather than inventing a pass if the host cannot present two
different sizes or two clients concurrently.

### 3A.10 Whole-branch review and docs
Update `docs/v4-plan3a-acceptance.md`, `docs/v4-plan3a.md`, the neshub/nesvideo
READMEs, and record the multi-client limits that remain (shared layer encode,
one window per connection, one catalog connection).

## Acceptance criteria

- Two remote windows of different committed sizes are presented concurrently
  by one `nesvideo` process, each decoding at its own profile.
- Two host connections stream concurrently; a third connection on the same
  window does not disturb either existing session.
- Closing one presenter/connection leaves the others' sessions, requests and
  frames intact.
- A catalog connection failure does not stop existing presenters.
- A source switch on one window produces exactly one refusal, one cancel, one
  re-subscribe and a keyframe-gated new session, with no media or catalog
  change on the other window.
- The full workspace passes, with the existing 29 ignored hardware/live tests
  recorded separately.

## Split of the rest of Plan 3

- **3B — Input.** Keyboard/pointer capture, v4 input messages, focus per
  presenter, injection on the host. Estimated 5–7 tasks.
- **3C — Audio.** Stereo Opus capture, encode/decode, in-band FEC, playback,
  no A/V sync. Estimated 6–8 tasks.
- **3D — Adaptive transport.** Dynamic FEC, measured feedback, rate control,
  and the controller gate. Estimated 5–7 tasks.

3A is the prerequisite for 3B (focus is per presenter) and 3C (one audio
clock/connection policy must be chosen after multi-client exists).
