# nesvideo

The reference client. A window, `nesclient`, and `nesrecon`.

```
cargo run -p nesvideo -- --ticket <ticket>
cargo run -p nesvideo
```

## v4 mode (Plan 2A / 2B1)

`--v4` bypasses the v2 receiver and displays one v4 stream:

```bash
DISABLE_NESCAPTURE=1 cargo run -p nesvideo -- --v4 --codec h264 --bitrate-kbps 10000
```

It needs a ticket from `neshub --v4`. It has no audio or lobby, and it refuses
v2-only flags (`--depth`, `--chroma`, `--dump-frames`). Input is present but
control-gated: a client watches until the host grants it the window's lease
(see [Input and control](#input-and-control)). The client must not run its own
capture layer on a machine that also hosts the stream;
`DISABLE_NESCAPTURE=1` prevents the self-capture and the layer's global
command-socket collision.

### Multi-window

`--all` presents every window in the settled catalog; `--windows 2,3` presents
exactly those ids. Each window gets its own native winit window, presenter and
v4 streaming connection, so one window closing does not stop its siblings. A
presenter whose transport drops re-dials up to three times with a bounded
backoff (250 ms, 1 s, 2 s) and its own stop flag; a sibling keeps its session,
and only an exhausted presenter closes its own window. One `CatalogConnection`
follows later open/change/close messages; a catalog loss stops discovery, not
the existing streams.

```bash
nesvideo --v4 --ticket "$TICKET" --all
nesvideo --v4 --ticket "$TICKET" --windows 2,3 --codec h264 --bitrate-kbps 4000
```

Without `--all`/`--windows`, `--window` and the no-flag path keep the original
single-window `NestriApp`. Wayland compositors may ignore the requested cascade
position; X11 applies it.


### Choosing a window

In Plan 2B1 the host advertises a catalog, and the client selects one entry:

```bash
nesvideo --v4 --ticket "$TICKET" --list-windows
nesvideo --v4 --ticket "$TICKET" --window 3 --codec h264 --bitrate-kbps 4000
```

- `--list-windows` connects, prints one line per catalog entry and exits without
  subscribing or starting a decoder. An empty catalog is only reported after the
  replay settles; a closed or refused connection is an error, not an empty list.
- `--window <id>` selects exactly that window. An id the host does not
  catalogue is an error; it is never replaced by the primary hint.
- With no `--window`, the primary entry is selected. No primary leaves the
  window open with a log and no subscription.
- A `WindowChanged` for the selected window re-subscribes at the new buffer
  size; `CAPTURE_UNAVAILABLE` drops the subscription but keeps the selection, so
  a later `WindowChanged`/`WindowOpened` resubscribes. A `WindowClosed` for an
  explicit `--window` ends that stream.

Plan 2B1 streams one window per connection. A `wl_shm` window (e.g. `foot`) is
listed but refused with `CAPTURE_UNAVAILABLE`; only a window with a committed
DMA-BUF has a source. See
[docs/v4-plan2b1.md](../../docs/v4-plan2b1.md) and
[docs/v4-plan2b1-acceptance.md](../../docs/v4-plan2b1-acceptance.md).

### Input and control

Every `--v4` client starts as a **viewer**. A viewer's key, pointer button and
scroll events are dropped by its own `ControlUi` before they reach the wire, so
watching changes nothing on the host. Control is a per-window lease:

- `Ctrl+Shift+D` opens or closes the local control menu; the chord's press and
  release never reach the game.
- `R` requests the lease, cancels a pending request, or releases the lease.
- `G` accepts a relayed request and `D` declines it. Only the controller can
  answer, and the decision moves the lease to the requester.
- `H` hides or shows other clients' remote cursors without forgetting them.

A request that finds no controller is granted after a three-second grace
period, so a second viewer has time to ask too. A lease ends on release, a
decline, an idle timeout, a disconnect, or when this client's window loses
focus (holding input across an unfocused window would leave keys down on the
host). Losing the lease releases only this client's held keys and buttons
first. The host refuses a handoff (`DragHeld`) while the controller still holds
a button; this client releases its own held input before sending an accept, so
the gesture ends at the handoff instead of being stolen mid-motion.

`--input-mode` chooses how a controller's keys are expressed:

```bash
nesvideo --v4 --ticket "$TICKET" --window 3                     # logical (default)
nesvideo --v4 --ticket "$TICKET" --window 3 --input-mode physical
```

- `logical` sends the symbol the client's layout labels. An AZERTY client's
  key labelled `W` reaches a QWERTY host as `w`.
- `physical` sends the USB HID usage of the key's position. The same key
  reaches the host as `z`, the key in that position, so WASD stays under the
  same fingers on every layout.

The mode applies from the next mapped event; a held key is released in the mode
it was pressed in. The flag requires `--v4`.

See [docs/v4-plan3b-acceptance.md](../../docs/v4-plan3b-acceptance.md).

Without a ticket it opens a list of hosts on this network -- agents started
with `neslet agent --lan` -- to pick a user, a game and stream it. A session
started that way is left back to the list with Ctrl+Shift+L, the button at the
top of the full overlay (Ctrl+Shift+D), or by holding a controller's Home
button; the game keeps running on the host and can be resumed from there.

Ported from `nestrilabs/nestri-video` at `60f66e2` on 2026-08-28, split against
decision 0039's boundary: decode, reconstruction and present timing went to
`crates/nesrecon`; the window, transport, audio and debug overlay stayed here.

Two seams point from the crate back into this app, and neither is the present
call:

- `nesrecon::PresentSurface` — implemented by `WinitSurface` in `src/lib.rs`.
  The app owns the window, the crate owns the surface and the present.
- `nesrecon::Overlay` — implemented by `EguiOverlay` in `src/overlay.rs`. The
  crate invokes it inside its own present path, so the debug UI draws over the
  reconstructed frame without the app touching present timing.

`nestri-protocol` is pinned by git rev rather than a sibling path, so this repo
builds without a neighbouring checkout. `.cargo/config.toml` sets
`git-fetch-with-cli` because that dependency is fetched over ssh.

## Measurement

```
nesvideo --from-file corpus.h264 --file-fps 0     # lockstep: measurement mode
nesvideo --from-file corpus.h264 --file-fps 60    # realtime: what a session looks like
```

The wire format is Annex-B, so a file from
`ffmpeg -i in.mkv -c:v copy -bsf:v h264_mp4toannexb out.h264` is the same kind of
bytes the network delivers.

`--file-fps 0` (lockstep) sends one access unit, waits for it to reach the screen,
and sends the next. Use it for anything being measured: the render loop takes
frames newest-wins, so a source running ahead drops frames silently, and a frame
dump with holes cannot be aligned against a reference.

Recording a corpus is a separate job with its own failure modes — see
[docs/CORPUS-RECORDING.md](docs/CORPUS-RECORDING.md), which is written to be
handed to someone outside the project.

### Dumping frames

```
nesvideo --from-file s540.h264 --file-fps 0 \
         --output-size 1920x1080 --passes deblock,easu,cas \
         --dump-frames dist540
```

Writes `frame_%06d.ppm` — the reconstruction's own output, read back before the
blit, so no cursor and no overlay is in it — plus a `run.json` naming what
produced it: the input's SHA-256, the decoded and output resolutions, the GPU
and driver, the chain with its parameters, and per-pass GPU time per frame.
0038's cost term is a property of *(GPU, driver, parameters)*, so a run that
does not record those three is not a cost measurement.

`--output-size` is not cosmetic: every pass writes at surface size, so this is
the `1080p` in "540p reconstructed to 1080p", and two runs being compared must
have used the same value. Without it the window goes fullscreen and the output
resolution is whatever the display happens to be.

`--dump-frames` refuses `--file-fps != 0` and `--file-loop` rather than warning.
At a fixed rate the render loop drops frames — measurably 2 of 60 on this
machine — and 0038's `F = p95ₙ FLIP(Rₙ, Dₙ)` needs frame *n* of one run to be
frame *n* of the other. The dumper also indexes by stream ordinal rather than
write count, and marks a run uncomparable if the ordinals are not contiguous.

`--pass-param cas.sharpness=0.4` (repeatable) is the axis a sweep moves along.
Whatever it sets ends up in `run.json`.

### Comparing two runs

```
ffmpeg -i master_1080.mkv -f image2 ref/frame_%06d.ppm
nescompare --reference ref --distorted dist540 --csv dist540.csv
```

`nescompare` works entirely on files — no GPU, no window, no driver — so anyone
holding the corpus can re-run it and get the same numbers. It reports **worst,
p5, p50 and mean**: 0038 reports percentiles because a gate the mean passes and
the worst 5% of frames fails is a gate that ships visible artefacts. PSNR and
SSIM are the right way up, so the tail to watch is the low end.

It refuses, rather than works around, the two mistakes that produce
plausible-looking nonsense: a frame-count mismatch (usually a benchmark that ran
for a fixed *duration* instead of a fixed frame count) and a resolution
mismatch (nothing here resamples, because a comparison across resolutions
measures the resampler).

**The ground truth should not come from nesvideo.** Produce it straight from the
lossless master with ffmpeg, as above — then no decoder, sampler or format
conversion of ours sits between the reference and the truth. Use a nesvideo dump
for the arm under test, and for a 1080p-direct control arm, `ffmpeg -i
s1080.h264 -f image2` is both simpler and more trustworthy than running it
through the client with the chain switched off.

PSNR and SSIM are what is implemented, not FLIP. 0038's thresholds are not
calibrated yet, so nothing here gates anything; what the corpus has to answer
first is whether 540p reconstructed beats 1080p direct at equal bitrate, and a
metric only has to *order* those two runs to answer it. The percentile
machinery is where FLIP drops in later; the reporting shape does not change.

### Encode the corpus with no B-frames

```
ffmpeg -i master_1080.mkv -vf scale=960:540 \
       -c:v libx264 -preset medium -bf 0 -b:v 4M \
       -bsf:v h264_mp4toannexb -f h264 s540.h264
```

**`-bf 0` is not optional.** The decode path emits frames in decode order and
does not reorder to presentation order, so a stream with B-frames comes out
scrambled: with `preset medium` (B-pyramid on) the first five frames arrived as
0, 4, 2, 1, 3. The frame *count* is right and the ordinals are contiguous, so
nothing in the harness notices — the numbers just come out about 6 dB worse than
they should, uniformly, which reads as "our chain is worse than bilinear".

This never surfaced in a live session because a low-latency encoder has no
B-frames to begin with; `-bf 0` is what production emits, so a corpus encoded
this way is also the more faithful test.

### Colour space

`--color-range tv|pc` and `--color-matrix bt709|bt601` say how to read the
stream's YUV samples. Neither can be inferred from the pixels: they are
signalled in the VUI (`video_full_range_flag`, `matrix_coefficients`), and
nothing in this path parses it yet — `rust_h264` reads past both. So a corpus
run has to state what its file actually is, and `run.json` records what it
stated.

This is not a detail. Both were hardcoded wrong, and the harness measured what
that costs: reading a limited-range stream as full range put black at 14 and
white at 240 instead of 0 and 255, and reading a BT.601 stream as BT.709 costs
about 10 dB of PSNR on its own. **Ten decibels is more than reconstruction is
being asked to win**, so a wrong value here does not add noise to a
measurement — it replaces it.

The defaults are limited range and BT.709, which is what our hosts encode. A
file produced by ffmpeg's scaler at 576 lines or fewer is BT.601, because that
is what ffmpeg's own heuristic picks — so a downscaled test clip usually needs
`--color-matrix bt601`. When in doubt, decode the same file four ways with
ffmpeg and compare each against the master; only one interpretation scores well:

```
for spec in tv:bt709 tv:bt470bg pc:bt709 pc:bt470bg; do
  r=${spec%%:*}; m=${spec##*:}
  ffmpeg -i in.h264 -vf "scale=in_range=$r:out_range=pc:in_color_matrix=$m" \
         -f image2 tmp/frame_%06d.ppm
  nescompare --reference ref --distorted tmp --limit 10
done
```

### Disk

A 1080p PPM is 6.2 MB, so a 1400-frame run is about 8.7 GB per arm. Budget for
it, or dump a subrange while iterating.
