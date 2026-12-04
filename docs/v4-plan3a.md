# v4 Plan 3A — multi-window presentation and multi-client isolation

Plan 3A makes a v4 host serve several clients at once and a v4 client present
several catalog windows at once. It builds on the Plan 2B2 compositor/layer
capture path; it does not change the v4 wire, the wall-clock or the capture
producer policy.

## Client

- One `ClientProfile` per connection. A presented window therefore has its own
  streaming connection, its own decoder and its own native `winit` window; a
  profile is never re-negotiated on a live connection.
- `MultiWindowApp` owns one `PresenterRegistry`. Each planned spec has one slot
  and at most one bound presenter. A catalog `Opened` for a selected window
  creates one slot and asks the shell to open one presenter; `Closed` removes
  exactly that presenter; `Changed` updates only that spec and leaves the
  streaming session to its own host `WindowChanged`.
- One `CatalogConnection` per client process follows later catalog messages.
  The initial plan comes from the settled `v4::fetch_catalog`; the catalog
  connection does not duplicate the quiet-gap settle. A catalog loss sets
  `catalog_lost`, stops discovery and never stops an existing presenter.
- Placement is a 24 px cascade clamped inside the selected monitor, remembered
  per remote window id for the process. Focus is a marker on one presenter,
  not a lifecycle action. Closing one window releases only that presenter and
  never promotes a sibling.
- The single-window `--window` path, the no-flag primary path and the 2A
  `--layer-capture` path keep `NestriApp` and are behaviorally unchanged.

## Host

- One `V4Host` owner task owns the catalog, the frame store, the source map and
  the per-window encoder/factory state. Each accepted connection gets its own
  connection task and its own client id; the host never serializes clients
  behind one another.
- Control and media are separate per-client queues. A media queue holds whole
  frames, not datagrams: a 1080p IDR of 90–273 packets occupies one slot. The
  control queue is biased ahead of media so a keyframe request or a close is
  never stuck behind video. Control overflow closes that client with
  `CLOSE_OVERLOADED = 0x13`; media overflow drops one frame and keeps the
  client.
- A client disconnect stops only its connection task and its encoder slots.
  Sibling sessions, their subscriptions and their frame deliveries are
  untouched.
- The shared layer encode is unchanged: one encoded layer stream is shared by
  all sessions on that window.

## Limits carried into 3B/3C/3D

- One profile per connection; no mid-stream profile change.
- One catalog connection per client process; its loss stops discovery only.
- Shared layer encode remains per window, not per client; per-client layer
  bitrate and encode isolation are deferred.
- No input focus model yet; 3B adds per-presenter focus/input after the
  presenter registry exists.
- No audio clock or FEC policy yet; 3C/3D choose those after multi-client
  transport exists.
- Wayland compositors own window placement; the cascade is only a request
  there. X11 applied it in the Task 7 probe.
- The multi path refuses `--output-size`, non-SDR `--colour-space`, `--passes`
  and `--pass-param` at startup: each presenter builds its own `Reconstructor`
  without a measurement chain, so accepting them would silently present
  defaults. The single-window path keeps them.

## Acceptance

`docs/v4-plan3a-acceptance.md` records the two-window, three-stream run:
window 2 at 1920x1080, window 3 at 1800x1100, three simultaneous streams, and a
third client closing while both presenters kept decoding. The run used the
compositor-only path, so the Plan 2B2 source-switch sequence and an isolated
catalog-transport loss are recorded as blocked rather than claimed.
