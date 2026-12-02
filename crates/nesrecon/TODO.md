# nesrecon — open work

Written 2026-08-31, for whoever picks this up next. **Assume no shared context**:
every item below states why it exists, what "done" looks like, how to prove it,
and what will go wrong if you rush it. Ranked by value, which is *not* the order
they were originally listed in — see "Why the order changed".

---

## 0. What you need to know first

### What this component is

`nesrecon` is the closed reconstruction SDK. It owns decode, the reconstruction
pass chain, and the present call as **one** boundary
([0039](https://github.com/nestrilabs/.nestri/blob/dev/decisions/0039-the-reconstruction-sdk-is-closed-and-the-guest-hook-is-open.md)).
The premise it exists to serve is
[0037](https://github.com/nestrilabs/.nestri/blob/dev/decisions/0037-render-less-than-you-present.md):
the server renders at a lower internal resolution and the client reconstructs to
the presented geometry, so one GPU serves more sessions. `apps/nesvideo` is its
harness — a real client that also happens to be how we measure it.

The chain today is `deblock → EASU → CAS`, all operating on RGBA, after a
YUV→RGB conversion. EASU is AMD FSR1's spatial upscaler; CAS is FSR1's sharpener;
deblock exists because AMD's own EASU preconditions (`ffx_fsr1.h:82-92`) require
an input with no banding and no non-pixel-granularity noise, which a low-bitrate
decoded frame violates on all counts.

### What has actually been measured, and the numbers to beat

Two real titles (Cyberpunk 2077, Counter-Strike 2), 600 aligned frames each, at
3/5/8 Mbps. Full write-up:
[what-two-real-titles-said-about-rendering-less.md](https://github.com/nestrilabs/.nestri/blob/dev/research/what-two-real-titles-said-about-rendering-less.md).

The one number to hold onto: on `cp2077_720pDOWNSCALED_5M.h264` upscaled to
1920×1080 with `--passes deblock,easu`, against `cp2077_1080p_master.mkv`:

```
PSNR luma p50  36.455 dB      SSIM luma p50  0.95029
```

**Any change to the chain must be checked against that number**, and a change
that moves it by more than ~0.01 dB has done something, intended or not.

**The cost figures in this file were never GPU time. Do not use them.**

They read: *"on an AMD Barcelo iGPU (RADV RENOIR) at 1080p output, p50 per
frame: deblock 3.29 µs, EASU 38.79 µs, CAS 10.06 µs — 52.1 µs total, 0.3% of a
60 fps frame"*, and the note below said they came from a query pool. There was
no query pool anywhere in this crate. Each pass wrapped `encode` in a
`std::time::Instant`, which measures how long it took the CPU to *record* the
pass's commands and never waits for the GPU. The claim is also impossible on its
face: EASU is twelve taps per output pixel, so 38.79 µs at 1080p would be about
1.8 Tetexel/s on an integrated GPU.

`pass_ns` in `run.json` is real GPU time now, from `vkCmdWriteTimestamp2` either
side of each pass. First measurement, on an **Intel Arc A310 (DG2), Mesa
26.3.0-devel**, 1080p output, p50 over 35 frames:

```
deblock  1116.82 µs      EASU  1448.75 µs      CAS  727.81 µs
total   3.29 ms — about 20% of a 60 fps frame
```

Per [0038](https://github.com/nestrilabs/.nestri/blob/dev/decisions/0038-perceptual-quality-is-a-gate-not-a-score.md)
cost is a property of *(GPU, driver, parameters)* and does not transfer, so that
is a number for this card and nothing else. **What does transfer is that the
chain is not free**, which is the opposite of what this file concluded from the
old figures — see "Why the order changed" below, which is now itself suspect.

### How to test anything here

```bash
cargo build --release -p nesvideo --bins

D=$(mktemp -d -p "$HOME")
./target/release/nesvideo \
  --from-file ~/nestri-corpus/corpus-cp2077/cp2077_720pDOWNSCALED_5M.h264 \
  --file-fps 0 --output-size 1920x1080 --passes deblock,easu \
  --dump-frames "$D/dump"
./target/release/nescompare \
  --reference ~/nestri-corpus/corpus-cp2077/cp2077_1080p_master.mkv \
  --distorted "$D/dump"
```

That is ~100 seconds end to end and it is the loop for everything below. The full
12-arm sweep is `apps/nesvideo/tools/measure.sh <corpus-dir> <title> 3M 5M 8M`,
about 20 minutes.

**Four rules that exist because each was learned the hard way.**

1. **Check `run.json` reported `"gaps": []`.** A run that dropped frames still
   produces a plausible number. `nescompare` refuses a gapped dump; do not work
   around it.
2. **Do not run two GPU jobs at once.** Contention drops frames and voids the arm.
3. **`cargo test` does not rebuild the binaries.** A stale binary has already
   produced one wrong conclusion in this project. Build before you measure.
4. **Only the `*DOWNSCALED*` arms carry signal.** The native-resolution arms
   (`cp2077_720p_*`, `cs2_720p_*`) are **void** — they are a *different
   recording*, so they sit against a ~24 dB content ceiling no matter the
   bitrate. Proof: the two lossless masters score 24.116 dB against each other.
   Frame-locked is not pixel-locked. If you record a new corpus, both resolutions
   must come from **one** run.

### Why the order changed

The original list led with performance work. Then the chain measured at 0.3% of a
frame budget, which means **making it three times cheaper is worth almost
nothing.** Items are now ordered by whether they unlock something (a capability)
or merely speed up something already fast (an optimisation). Optimisations are
still worth doing; they are just not worth doing first, and they are not worth
risking the measured quality number for.

> **This reasoning rests on a number that was not what it claimed to be.** The
> 0.3% came from CPU command-recording time; the first real GPU measurement puts
> the chain at about 20% of a 60 fps frame on an Arc A310. Item 2 below — moving
> EASU to the luma plane, "perhaps 3× cheaper" — was ranked as an elegance
> exercise on that basis. It is worth re-ranking against a real measurement, on
> the production card, before anyone takes the ordering here as settled.

---

## 1. ~~Port `device_clock` and `timestamp_pool`~~ — done

Landed as `src/vulkan/device_clock.rs` and `src/vulkan/timestamp_pool.rs`, with
the MIT notice preserved. `HostInstant` is the distinct type this section asked
for, `VK_KHR_calibrated_timestamps` is requested only when the device has it and
its absence logs and degrades, and the per-pass timings in `run.json` now come
from the query pool rather than from a stopwatch around command recording.

Not done: the third proof below — present timestamps tracking vblank on a 60 Hz
output — which needs the display feedback half of the layer
(`VK_EXT_present_timing`), not just the clock. The clock is what that work needs
first, and it is here.

The original text follows.

### Original: a capability, do this first

**Why.** Nothing that generates or paces frames can be built before a present
clock we trust. To place a frame correctly you must know when the display will
actually show it, and to convert a GPU timestamp into something comparable with
host time you must correlate the two clocks. Get this wrong and generated frames
land at uneven times, which looks *worse* than not generating at all.

This became the top item because of the amended tier ladder
([0042](https://github.com/nestrilabs/.nestri/blob/dev/decisions/0042-reconstruct-by-a-small-ratio-not-from-a-small-frame.md)):
every frame a tier presents is a frame the server rendered, and **frame
generation is a client-side toggle the customer owns.** That toggle is in
`nesrecon`, and it needs this clock.

**Source.** `~/projects/low_latency_layer/src/` — `device_clock.{hh,cc}` (60 + 92
lines) and `timestamp_pool.{hh,cc}` (179 + 254 lines). **MIT licensed**
(Korthos Software Pty Ltd), so porting is fine; preserve the copyright notice in
the ported files.

**What it actually does.** `DeviceClock` wraps
`VK_KHR_calibrated_timestamps`: it asks the driver for a device timestamp and a
`CLOCK_MONOTONIC_RAW` host timestamp in the same call, stores the pair plus the
driver's reported error bound, and re-calibrates on a background thread every
second. `ticks_to_time` then maps a GPU tick count to a host instant using
`timestampPeriod`. The C++ deliberately makes `DeviceClock::time_point` a
distinct type from `steady_clock::time_point` so the two can never be compared by
accident — **keep that distinction in the Rust port**, with a newtype rather than
a bare `u64`, because the entire class of bug here is comparing a GPU number to a
CPU number.

**Done looks like.** A `device_clock` module in `nesrecon` exposing a monotonic
host-domain instant from a GPU tick count, with recalibration, and
`timestamp_pool` managing the query pool that produces those ticks.

**How to prove it.** This has no quality test — it is a clock, not a filter. Test
that (a) `ticks_to_time` is monotonic for monotonic ticks, (b) two calibrations a
second apart agree within the driver's reported error bound, (c) present
timestamps track vblank on a 60 Hz output to well under a frame. ~~Note the existing per-pass timings in `run.json` already come from a query
pool, so compare against those for sanity.~~ They did not, and there was no
query pool — see the correction at the top of this file.

**Trap.** `VK_KHR_calibrated_timestamps` is not universally present.
[0041](https://github.com/nestrilabs/.nestri/blob/dev/decisions/0041-our-card-is-one-host-not-the-fleet.md)
says hosts are customer-supplied and heterogeneous, so **the absence of the
extension must degrade rather than fail** — fall back to host-side pacing and say
so in a log line, do not panic and do not silently produce garbage timings.

---

## 2. Run EASU on the luma plane, before YUV→RGB — optimisation, highest risk

**Why.** The mpv port of FSR1 records **4+2 texture lookups against 12+5** for
this reordering. EASU's edge analysis wants luma; when the source is video, luma
arrives as its own plane, so it is free. A game-engine upscaler cannot do this. A
video client can, and it is the single largest efficiency win available in the
chain.

**Be honest about the value.** The chain is 52 µs. This makes it perhaps 3×
cheaper, i.e. saves ~35 µs on a 16,670 µs frame. **Do it for elegance and for
weak clients, not because anything is slow.** Moonlight PR #1557 does record a
real case where it matters — on an N95 iGPU the enhancement stopped fitting in a
frame — which is the 0041 heterogeneous-fleet argument, not our own card.

**What has to change.** Currently: `YuvConverter::dispatch_views` writes RGBA at
*decoded* resolution (`vulkan/yuv_convert.rs`, `ConvertInputs` takes separate Y
`R8` and UV `R8G8` plane views), then `PostProcessChain` runs on RGBA
(`vulkan/postprocess.rs`). Target order:

```
deblock(Y) → EASU(Y) → chroma upscale(UV) → YUV→RGB at output res → CAS(RGB)
```

Both deblock and EASU move into the plane domain. That **breaks the RGBA
assumption `PostProcessChain` is built on**, which is why this is a careful day
and not an evening. Note the conversion itself gets *more* expensive (it now runs
at 2.07 MPix instead of 0.92), so the win is real but smaller than "3× on EASU"
suggests — measure it, do not assume it.

Deblock moving before EASU is not incidental, it is more correct: AMD's
precondition is about EASU's *input*, and deblocking is a luma-domain operation.

**Trap, and it is a bad one.** Chroma will be upscaled separately (bilinear on
U/V is standard — everyone does it). **Luma PSNR structurally cannot see a chroma
regression.** `nescompare` already computes `psnr_rgb`; `measure.sh` does not
print it. **Wire RGB PSNR into the harness as part of this change**, before you
trust any number from it. Also confirm `YuvConverter` tolerates Y at 1920×1080
with UV at 960×540 — still exactly half, so it may just work, but it is an
assumption to verify rather than believe.

**Done looks like.** Luma PSNR within ~0.01 dB of 36.455, RGB PSNR unregressed,
and the lookup count actually down. If luma holds and RGB drops, chroma is broken
— that is the expected failure and the reason for the extra check.

---

## 3. Add SGSR1 as a cheap rung — optimisation, small and self-contained

**Why.** A cheaper spatial upscaler for weak clients, and a second data point
against EASU. Least risky item here: it is additive, so it cannot regress
anything that already works.

**Source.** `~/projects/moonlight-qt/app/shaders/enhancer/QUALCOMM/sgsr1.h` (163
lines) and `sgsr1_shader.hlsl` (102 lines), **BSD-3-Clause**, Qualcomm Innovation
Center. Already on disk — nothing to clone. Preserve the SPDX header.

**What to do.** Port the HLSL to Slang, add a `PassType::SGSR1` in
`vulkan/passes/mod.rs` (which needs a name in `from_name`/`name`, defaults in
`default_params`, and the required `output_format`), and a pass module beside
`easu.rs`. Note `OperationMode` in `sgsr1.h` selects RGBA/RGBY/LERP variants —
pick one deliberately and record which in a comment.

**Done looks like.** `--passes deblock,sgsr1` runs, and its PSNR against the
36.455 baseline is *worse but cheaper*. That is the point of a cheap rung; a
result where it is better than EASU means something is wrong with our EASU, not
that SGSR1 is magic.

---

## 4. Retake pass costs on the 9060 XT

Every timing in this file is from a Barcelo iGPU. Per 0038 cost is per-model and
does not transfer. This is a re-run, not development: the numbers land in
`run.json` automatically. Do it whenever the production host is free.

---

## 5. Known defects, deliberately not fixed

These were found and left. Each is recorded so the next person does not
rediscover it and think it is news.

- **`DecodedFrame` has no lifetime tie to the frame ring.** Nothing stops a frame
  outliving the ring that owns its images. Has not bitten us because the current
  call sites are all short-lived. The real fix is `Arc`-ing the ring, not adding
  a lifetime parameter that will fight every caller.
- **`Overlay::prepare` takes `&VkCtx`** when it needs an upload-only handle.
  Narrowing it would stop the overlay from being able to touch the swapchain,
  which is `nesrecon`'s per 0039.
- **Per-pass output format is fixed** at `R8G8B8A8_UNORM` in each pass
  (`ATTACHMENT_FORMAT` in `easu.rs`/`cas.rs`). It should come from the chain, and
  it will need to when an HDR or 10-bit rung appears. Note the history: these
  passes previously declared the *swapchain* format in
  `color_attachment_formats` while allocating `R8G8B8A8`, which is a real spec
  violation RADV happened to tolerate, and it made dumped frames come out with R
  and B swapped.
- **No chroma-scale uniform in `yuv_convert.rs`.** Assumes 4:2:0. Fine for every
  stream we produce; wrong the day something hands us 4:2:2 or 4:4:4, and it will
  be wrong silently.
- ~~**`cas.rs:160` initialises the CAS uniform with a sharpness value that is
  dead code.**~~ Fixed: the pass reads `default_params` now, so there is one
  source. The uniform it lived in is gone as well — parameters travel in the
  root.

---

## 6. Measurement debt

- **`measure.sh` runs `deblock,easu,cas`,** which is now `cas` at sharpness 0, so
  its rows should match the `deblock,easu` numbers. Simplify it to `deblock,easu`
  and stop implying CAS is in the shipping chain.
- **`measure.sh` does not print RGB PSNR** though `nescompare` computes it. See
  item 2 — this becomes mandatory the moment chroma takes a different path from
  luma.
- **The 1.33× rung is unmeasured.** 0042's `lg` and `xl` both depend on
  1080p→1440p, which is the ratio Moonlight PR #1557 recommends and we have never
  run. It needs a 1440p reference master.
- **The 120 fps rungs are unmeasured.** They carry twice the pixel rate of their
  60 fps siblings at the same bitrate, so they may look *worse* while costing
  twice as much. 0042 open question 1.
- **`C` versus internal resolution is unmeasured**, and it is the whole of 0037's
  density claim — 0037 falsifier 1. Measure **GPU time per frame**, not frame
  rate: an uncapped title at 720p produces more frames rather than using less
  card, so an fps ratio read as a saving measures nothing.
