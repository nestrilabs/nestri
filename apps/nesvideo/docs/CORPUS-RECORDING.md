# Recording brief — two titles, three resolutions each

**Audience:** whoever has **Cyberpunk 2077** and **Counter-Strike 2** installed.
Works read straight through by a person, or handed to a coding agent as a spec.
No knowledge of our project is needed.

**Time:** about an hour per title, most of it waiting for runs.

**The two titles are not interchangeable and we need both.** Cyberpunk is the
GPU-heavy case, where the thing we are testing should work best. CS2 is the
CPU-heavy case, where it may not work at all — and CS2's frame-rate numbers are
a second, independent result in their own right (§4.0). Doing only Cyberpunk
would tell us the flattering half.

---

## If you only read one thing

For **each** of the two titles, we need **three recordings of the exact same
camera path**, each rendered at a different resolution:

| Run | Game render resolution | Cyberpunk | CS2 |
|---|---|---|---|
| A | **1920 × 1080** | `cp2077_1080p.mkv` | `cs2_1080p.mkv` |
| B | **1280 × 720** | `cp2077_720p.mkv` | `cs2_720p.mkv` |
| C | **960 × 540** | `cp2077_540p.mkv` | `cs2_540p.mkv` |

All three are 16:9, which matters — a different aspect ratio changes the field of
view and the runs stop being comparable.

**The deliverable is the alignment, not the video.** Frame 500 of run C must show
the camera in the same place as frame 500 of run A. If the three files have
different frame counts, or the same count but drifting content, the recording is
unusable no matter how good it looks — so §5's verification is not optional, and
it is the part to do *before* transferring several GB.

Two things will silently destroy a recording, and both produce files that look
fine: the display upscaling a 540p game back to 1080p before it is captured
(§2), and the frame rate varying between runs (§3, §4).

**Do one title completely, verify it, then do the other.** If something about the
method is wrong, it is better to find out after three runs than after six.

---

## 0. Why, in two sentences

We are testing whether a game rendered at low resolution and reconstructed back
up looks better than the same game rendered at full resolution, when both are
compressed to the same bitrate. That needs the same frames at two resolutions so
a program can compare them pixel by pixel — which is why the camera path has to
be identical and why a normal playthrough cannot be used.

Nobody will be judging these by eye. A program computes the comparison, which is
why frame-for-frame alignment is a hard requirement rather than a nicety.

---

## 1. Capture the game's real pixels, not an upscaled display

**The trap:** if the game runs at 960×540 in fullscreen, the monitor scales it up
to 1920×1080 before anything else sees it. Recording that gives us a 1080p video
of an upscaled 540p image — which is not what we asked for and, worse, looks
*plausible*. It would quietly answer a different question than the one being
asked.

**So: run the game windowed at the target resolution and capture the window.**

For a **native Linux** game (CS2), there is a better option if it is installed:
**`obs-vkcapture`** hooks the game's Vulkan swapchain and hands OBS the game's
own frames, so no window compositing or scaling can get in the way. Launch the
game with `obs-gamecapture %command%` and use OBS's **Game Capture** source. If
you have it, use it; if not, Window Capture below is fine.

### With OBS Studio (easiest)

For **each** run, before recording:

1. Set the game's resolution and put it in **Windowed** mode.
2. In OBS, use a **Window Capture** source on the game window (not Display
   Capture, not Game Capture on a fullscreen window).
3. **Settings → Video**:
   - **Base (Canvas) Resolution** = the run's resolution exactly
     (`1920x1080`, `1280x720`, `960x540`)
   - **Output (Scaled) Resolution** = **the same value**
   - **Downscale Filter**: irrelevant when they match, but set **Bicubic** and
     confirm the two fields are equal.
   - **Common FPS Values** = the cap from §2.
4. Right-click the source → **Scale Filtering → Disable** (or **Point**). Make
   sure the source is not stretched — the preview should show it at 1:1 with no
   black bars and no cropping.
5. **Settings → Output → Recording**:
   - **Recording Format**: `mkv` (Matroska)
   - **Recording Quality**: use **Custom Output (FFmpeg)** if available, with:
     - Container: `matroska`
     - Video Encoder: `libx264`
     - Video Encoder Settings: `qp=0`
     - Rate control: none/ignore
     - Keyframe interval: `1`
   - If Custom Output is too fiddly: **Recording Quality → Lossless Quality**
     works, but files are very large. Either is acceptable.
   - **Encoder: software (x264), not NVENC/AMF/QSV.** We need this master to be
     lossless; hardware encoders are not.

`qp=0` in `yuv420p` is lossless in the colour format our pipeline actually uses,
so nothing that matters is lost and the files stay a manageable size.

6. **Settings → Advanced → Video** (this one is easy to miss and it matters):
   - **Color Format**: `NV12` is fine.
   - **Color Space**: `709`
   - **Color Range**: `Full`

   These three are why: a colour range or matrix mismatch between your master
   and our decode costs about **10 dB** of measured quality — more than the whole
   effect we are trying to measure — and we found that the hard way this week by
   shipping it. If OBS records limited range and we read the file as full range
   (or the other way round), black lands at 16 instead of 0 and every number is
   wrong in a way that looks plausible. If your OBS build words these
   differently, or does not offer them, **write down what it does say** in the
   notes and we will handle it on our side. Do not guess.

### With ffmpeg directly (if you prefer, Linux)

```bash
# X11, capturing a window's exact geometry (get WxH+X+Y from xwininfo)
ffmpeg -f x11grab -framerate 30 -video_size 960x540 -i :0.0+X,Y \
       -c:v libx264 -qp 0 -g 1 -pix_fmt yuv420p cp2077_540p.mkv
```

Do **not** add any `-vf scale=...`. If you find yourself typing `scale`,
something has gone wrong.

---

## 2. No overlays in the recording

Anything drawn on top becomes part of the image we measure.

- Steam overlay: **off** (Steam → Settings → In Game → uncheck).
- MangoHud: if used for the frame cap, set `no_display=1`.
- Discord/GeForce/AMD overlays: off.
- OBS's own stats/preview: not recorded, fine.
- Cyberpunk's **results screen** at the end, and any CS2 loading/scoreboard
  frames, are fine — we trim them. Just make sure the fly-through or demo
  playback itself is clean.

---

## 3. Cyberpunk 2077 — the GPU-heavy case

### 3.1 Settings — identical for all three runs except resolution

Set these once, then change **only** the resolution between runs.

**Must be OFF.** These either add noise that the thing we are testing is
documented to handle badly, or make two runs differ from each other:

| Setting | Why |
|---|---|
| **Film Grain** | Adds high-amplitude noise. AMD's own upscaler documentation: *"There should be no high amplitude noise in the input."* This single setting can invalidate the run. |
| **Motion Blur** | Smears exactly the detail being measured. |
| **Chromatic Aberration** | Adds colour fringing that is not in the source image. |
| **Depth of Field** | Blurs regions unpredictably. |
| **Lens Flare** | Bright transient artifacts. |
| **DLSS / FSR / XeSS / any upscaling** | We are measuring our own reconstruction. If the game upscales, we measure theirs. Set to **Off** or **Native**, never "Quality"/"Balanced"/"Auto". |
| **Dynamic Resolution Scaling** | Changes render resolution mid-run. Fatal. |
| **Resolution Scale** (if separate) | Must be **100%**. |
| **Ray Tracing / Path Tracing** | Off. RT denoisers are temporally unstable, which would confound a flicker measurement, and it costs frame rate we need for §3.2. |
| **V-Sync** | Off. Interacts badly with the frame cap. |

**Must be the same across runs:** quality preset (**High** is fine), windowed or
borderless windowed display mode, HDR off. Once set, do not touch again.

### 3.2 Lock the frame rate — the step that makes alignment possible

Cyberpunk's benchmark is a **fixed-duration** camera fly-through, not a fixed
number of frames. So at 540p the game runs faster and produces *more* frames over
the same camera path than at 1080p. Uncapped, the three runs cannot be aligned at
any frame index.

**Fix: cap all three runs to the same frame rate, chosen so the slowest run never
drops below it.**

1. Run the benchmark once at **1080p** uncapped and note the **minimum** fps (the
   benchmark reports min/avg/max at the end).
2. Choose a cap **comfortably below that minimum** — round down hard. If 1080p min
   is 42, use **30**. If min is 34, use **24**. A cap the game misses even
   occasionally reintroduces the problem.
3. Apply it:
   - **Preferred:** in-game **Settings → Video → Max FPS**.
   - **Otherwise:** MangoHud. Steam launch options `mangohud --dlsym %command%`,
     with `fps_limit=30` and `no_display=1` in `~/.config/MangoHud/MangoHud.conf`.
   - **Or:** `strangle 30 %command%` if libstrangle is installed.
4. **Same cap for all three runs.** Write the number down.

Then run the benchmark three times — 1080p, 720p, 540p — recording each per §1.

> **Report the achieved min fps for each run.** If any run's minimum is below the
> cap, say so: that run dropped frames and we need to know rather than find out
> later.

---

## 4. Counter-Strike 2 — the CPU-heavy case

CS2 runs natively on Linux, which changes nothing about the capture — §1 applies
unchanged — and makes one option *better*: `obs-vkcapture` can hook a native
Vulkan game and hand OBS the game's own swapchain, which sidesteps the window
compositing path entirely. Plain OBS **Window Capture** is fine too.

### 4.0 CS2's frame rates are a result, not just a means

Read this before running, because it changes what you write down.

We expect CS2 to be limited by the CPU rather than the GPU. If that is right,
dropping from 1080p to 540p will **barely raise the frame rate** — perhaps a few
percent, where Cyberpunk might gain 60% or more.

That is not a failed run. **It is one of the things we are trying to find out**,
and it decides whether a whole approach is worth anything for titles like this
one. So please record the fps figures for all three CS2 runs as carefully as the
video itself, even — especially — if they look boringly identical.

### 4.1 Get a demo file, and prefer a public one

CS2's deterministic mechanism is **demo playback**, which is better than a
benchmark: a demo replays a fixed sequence of game ticks, so the content is
identical every time by construction.

- **Best: a professional match demo from HLTV** (`hltv.org`, any recent match,
  free). Public and byte-identical for anyone, so a stranger can reproduce our
  numbers from the same input. **Tell us which match and give us the download
  link or the file.**
- **Acceptable: record your own.** In a casual/deathmatch game, console
  `record mydemo`, play 2–3 minutes, `stop`. Then **send us the `.dem` file
  along with the videos** — without it the recording is not reproducible.

Put the `.dem` in `.../csgo/` (CS2's game directory) so `playdemo` can find it.

### 4.2 Settings — identical for all three runs except resolution

| Setting | Value | Why |
|---|---|---|
| **FidelityFX Super Resolution / NIS / upscaling** | **Disabled** | Same reason as Cyberpunk: we measure our reconstruction, not theirs. |
| **Multisampling (MSAA)** | **None** | MSAA changes the aliasing character, and a server rendering at 540p would not pay for it. Off keeps the three runs comparable and matches what we would actually render. |
| **V-Sync** | Off | |
| **Nvidia Reflex** | Off/Disabled | |
| **Boost Player Contrast** | Off | Alters the image. |
| **Motion blur / film grain**, if present | Off | Same reasons as §3.1. |
| Everything else (shadows, textures, shaders…) | pick once, **never change** | |
| **Display mode** | **Windowed** at the target resolution | §1. |

### 4.3 Hide the HUD — it is drawn *into* the frames we measure

A demo draws a playback bar and the normal game HUD. Both become part of the
image, and both are the kind of hard-edged synthetic overlay that would distort
the comparison. In the console before recording:

```
sv_cheats 1
cl_drawhud 0
cl_draw_only_deathnotices 1
cl_showfps 0
net_graph 0
```

Close the demo playback UI if it is showing (`demoui` toggles it). Then check the
frame visually: **ideally nothing on screen but the game world.** If some element
will not go away, note it in the notes file rather than working around it
silently.

### 4.4 Fixed timestep — try this first, it is much better than a frame cap

Source-family engines can advance the simulation in **fixed time steps** rather
than in real time, which makes the frame count exact and immune to dropped
frames — no cap needed, no risk of divergence:

```
sv_cheats 1
host_timescale 1
host_framerate 60
playdemo mydemo
```

With `host_framerate 60`, the engine advances exactly 1/60 s per rendered frame
regardless of how long that frame took. **All three resolutions then produce the
same number of frames at the same camera positions, exactly.**

**Verify it worked rather than assuming.** Record a short test at 1080p and 540p
and check the frame counts match (§5a). CS2 is Source 2 and its console surface
has changed over time, so if `host_framerate` is missing, rejected, or visibly
does nothing:

**Fall back to the §3.2 method** — cap all three runs to a frame rate the 1080p
run holds comfortably (`fps_max 60`, and in a demo CS2 will usually hold it),
and verify with §5. Say in the notes which of the two methods you used; it
changes how much we trust the alignment.

### 4.5 Then

Play the same demo three times — 1080p, 720p, 540p — recording each per §1, and
**start playback from the same point every time.** `demo_gototick <tick>` before
you begin recording makes that exact rather than approximate; pick a tick a few
seconds in, use the same number for all three runs, and write it down.

---

## 5. Verify before sending — the acceptance test

Run these. If any check fails, the recording needs redoing, and it is much
cheaper to find out now.

### 5a. Resolution and frame count

```bash
# run once per title: PREFIX=cp2077, then PREFIX=cs2
PREFIX=cp2077
for r in 1080p 720p 540p; do
  echo "== ${PREFIX}_${r}.mkv"
  ffprobe -v error -select_streams v:0 -count_frames \
    -show_entries stream=width,height,nb_read_frames,r_frame_rate \
    -of default=nw=1 "${PREFIX}_${r}.mkv"
done
```

**Required:**
- Widths/heights are exactly `1920x1080`, `1280x720`, `960x540` — **not** all
  1920x1080 (that means §3's trap happened).
- **`nb_read_frames` is the same for all three**, or within a handful of frames.
  A large mismatch means the frame cap did not hold (§2).

### 5b. Alignment spot-check — the important one

Pull the same frame index out of each file and look at them side by side:

```bash
PREFIX=cp2077
for r in 1080p 720p 540p; do
  for n in 100 500 900 1400; do
    ffmpeg -v error -i ${PREFIX}_${r}.mkv -vf "select=eq(n\,$n)" -fps_mode passthrough \
           -frames:v 1 check_${PREFIX}_${r}_$n.png
  done
done
```

Open the three `check_*_500.png` for one title at a time. **The camera must be in the same position
in all three images** — same buildings, same angle, same characters in the same
place. The 540p one will look softer and blockier; that is expected and is the
whole point. What matters is that it is the *same moment*.

If the camera has drifted between the three, alignment failed. Say so — a
misaligned corpus is worse than none, because the numbers computed from it look
real.

---

## 6. What to send

Per title, three video files. Plus, once, a notes file and — if CS2 — the demo.

```
cp2077_1080p.mkv   cs2_1080p.mkv
cp2077_720p.mkv    cs2_720p.mkv
cp2077_540p.mkv    cs2_540p.mkv
recording_notes.txt
mydemo.dem          (or the HLTV match name + link)
```

Please fill in all of `recording_notes.txt`. A recording whose conditions are not
written down cannot be used as evidence, and re-deriving them later is
impossible:

```
── Machine ─────────────────────────────────────────
GPU model:
GPU driver + version:
OS / distro + kernel:
Capture tool + version:
Capture encoder settings:

── Cyberpunk 2077 ──────────────────────────────────
Game version / patch:
Proton version (or "native"):
Quality preset used:
Ray tracing:               (should be: off)
Upscaling (DLSS/FSR/XeSS): (should be: off/native)
Film grain / motion blur / chromatic aberration / DoF / lens flare:  (all off?)
Dynamic resolution:        (should be: off)
V-Sync:                    (should be: off)
Frame rate cap used:
Uncapped 1080p benchmark min fps:
Achieved min fps  — 1080p:            720p:            540p:
Frame counts (5a) — 1080p:            720p:            540p:
Alignment spot-check (5b) passed?  yes / no / notes:

── Counter-Strike 2 ────────────────────────────────
Game version / build:
Demo source:               (HLTV match name + link, or "own recording, file attached")
Starting tick (demo_gototick), if used:
Timing method used:        host_framerate 60  /  fps_max cap  — WHICH ONE?
  if fps_max: cap used:
Upscaling (FSR/NIS):       (should be: disabled)
MSAA:                      (should be: none)
Other settings changed from default:
HUD fully hidden?          yes / no — if no, what is still visible:
Average fps       — 1080p:            720p:            540p:
Minimum fps       — 1080p:            720p:            540p:
Frame counts (5a) — 1080p:            720p:            540p:
Alignment spot-check (5b) passed?  yes / no / notes:

── Colour (§1 step 6) ──────────────────────────────
OBS Color Format / Space / Range, exactly as the UI words them:
  (or, if you used ffmpeg: the exact command line)

── Anything else ───────────────────────────────────
Anything unusual, anything you had to work around, anything you are unsure of:
```

Finally, run this in the folder you are sending and include the output:

```bash
sha256sum *.mkv *.dem > SHA256SUMS
```

It costs a minute and it means every number we publish can be traced to the
exact bytes it came from. Our tooling records the same digest for whatever it
reads, so the two can be checked against each other rather than trusted.

That last line matters more than it looks. If something felt off, write it down
rather than smoothing it over — a known-imperfect corpus is usable, a silently
imperfect one is not.

---

## 7. Notes for an agent doing this

- Do not "helpfully" normalise the files to a common resolution, re-encode them,
  or scale anything. **The differing resolutions are the data.**
- Do not substitute a lossy or hardware encoder for the master.
- Do not use a normal gameplay recording in place of the benchmark or the demo.
  Determinism is the requirement; care and skill are not substitutes for it.
- **Do not drop CS2 because its numbers look uninteresting.** Frame rates that
  barely move between 1080p and 540p are a positive result (§4.0), not a failure,
  and reporting them accurately is the point.
- If Cyberpunk's in-game **Max FPS** does not exist in this build, use MangoHud or
  libstrangle rather than skipping the cap. Skipping it makes the corpus unusable,
  silently.
- For CS2, attempt `host_framerate` first and **verify by comparing frame counts**
  rather than assuming it worked. Report which timing method was actually used —
  it changes how much the alignment can be trusted.
- If a run drops below the cap and lowering the preset will not fix it, stop and
  report the numbers. Lowering the cap is the correct fix, and it means
  re-recording **all three** runs of that title, not one.
- Do not omit the colour settings in §1 step 6 or the `SHA256SUMS` file. Neither
  is paperwork: a colour-range mismatch is worth about 10 dB, which is larger
  than the effect being measured, and a digest is the only thing that lets a
  number be traced to the bytes it came from.
- Prefer reporting a failed check over delivering files that pass §5a and fail
  §5b. Numbers computed from a misaligned corpus look real.
