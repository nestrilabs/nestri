# v4 Plan 3A acceptance — multi-window, multi-client

This is the recorded run for Plan 3A. One `nesvideo` process presented two
windows on one event loop, a third client joined one of them, and closing that
third client left the two-window run receiving frames. The host ran the
compositor path (`sources=0x01`) with no layer producer, so the Plan 2B2
source-switch sequence was not repeated here; its record is
`docs/v4-plan2b2-acceptance.md`.

- binaries: `ca99c85` (nescope / neshub / nesvideo), rebuilt before the run
- host: AMD Radeon RX 9060 XT (RADV GFX1200), Mesa 27.0.0-devel, Vulkan 1.4.368,
  Linux 7.4.0-rc4-1-cachyos-rc-horse, live Wayland
- compositor: nescope 1920x1080, `--xwayland --x-display 9`,
  `--render-device /dev/dri/renderD128`
- presented windows: `2` = `Vkcube X11` 1920x1080, sources `0x01`;
  `3` = `Alacritty` 1800x1100 (catalog first reported 1800x1135, then the
  committed buffer settled at 1800x1100), sources `0x01`
- presentation: `nesvideo --v4 --ticket <ticket> --windows 2,3 --codec h264
  --bitrate-kbps 4000`; the multi app opened one native window per spec and
  started one streaming connection per presenter
- connections:
  - multi presenter for window 2 — stream `1`, H.264, 1920x1080
  - multi presenter for window 3 — stream `3`, H.264, 1800x1100 (after the
    `WindowChanged` re-subscribe from 1800x1135)
  - third client `--window 2` — stream `4`, H.264, 1920x1080
  - host encoders: `active=1` for window 2, `active=2` after window 3, and
    `active=3` when the third client joined; `limit=8`

## Frame counts

At `13:09:21Z`, after the third client had ended, the two multi presenters had:

- window 2 (vkcube, animating): `frames_total=89`, `decoded_total=89`
- window 3 (alacritty, static terminal): `frames_total=1`, `decoded_total=1`

The third client decoded `frames_total=8` on window 2 before it was killed at
`13:08:18Z`. Both multi presenters kept their `received_fps`/`decoded_fps=1`
and their counters advanced from `23`/`1` at `13:08:15Z` to `89`/`1` at
`13:09:21Z`, so the close removed only the third connection.

## Disconnect

`kill <third-client-pid>` at `13:08:18Z`. The host logged
`v4 control stream read failed: connection lost client=7` at `13:08:48Z`
(the control-stream close timeout), while both multi presenters continued
receiving and decoding. No sibling was stopped, no window was removed, and the
host's encoder count returned to two sessions on window 2/3.

## Catalog loss and source switch

- **Catalog connection loss:** not exercised live. The catalog connection is an
  in-process task in the multi client, and the run has no way to sever only that
  transport (killing neshub would also kill the stream connections). The
  non-destructive handling is covered by
  `multi::app::a_catalog_failure_is_returned_and_does_not_touch_presenters` and
  `MultiWindowApp::user_event`'s `Lost`/`Closed` arms, which only set
  `catalog_lost`; Task 11 records this as `BLOCKED — no isolated catalog-only
  transport fault injection`.
- **Source switch:** `BLOCKED — the run used the compositor-only path
  (`DISABLE_NESCAPTURE=1` on the client, no nescapture implicit layer loaded),
  so every window advertised `sources=0x01` and there was no LAYER producer to
  switch to. The Plan 2B2 acceptance run exercised the compositor→layer→
  compositor switch, one refusal, one cancel, one re-subscribe and the keyframe
  gate; Plan 3A changes only the catalog-to-presenter routing, not the per-
  window source selection.

## Limitations observed

- one `ClientProfile` per connection: each presenter dials separately, so a
  three-client run has three streams and three decoder instances;
- the host's `active=3` encoders are per `(client, window, codec, profile)`;
  the two multi presenters shared the process-wide encoder budget but not an
  encoder;
- one catalog connection per client process; its loss stops discovery only;
- Wayland compositors ignore the client's requested cascade position on this
  host; placement is a request, not a guarantee (X11 applied it in Task 7's
  probe);
- the 1 fps counters reflect static or slowly changing source content and
  damage-driven compositor frames, not a stream cap.

## Suite

```text
cargo test --workspace: 1332 passed, 0 failed, 29 ignored (43 targets)
cargo check --workspace --all-targets: exit 0
cargo fmt -p nescope -p neshub -p nesvideo -p nesclient -- --check: clean
cargo fmt --all -- --check: fails only on the pre-existing
  apps/nesinit/src/services.rs:911 assertion formatting
```
