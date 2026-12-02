# pixelforge upgrade: v0.9.1 to v0.14.1

The imported client pins pixelforge `936d412` (v0.9.1). Upstream is `v0.14.1` (`b5c20ff`), 153 commits and 184 files ahead. This is not a version bump.

## What the upgrade brings

- H.265 and AV1 decoding, including AV1 film grain.
- A shared Vulkan instance and queue guards; submissions lock the queue they use.
- Live bitrate changes on a running encoder.
- B-frames for all three codecs, and an encoder that keeps its DPB within the stream level.
- Typed decode errors, a `tools/` crate, and a much larger test suite.

## Breaking changes that reach `nesrecon`

- `VideoContextBuilder::build_from_existing_decode` → `build_from_existing`.
- `DecodeConfig::h264()` → `DecodeConfig::new(Codec::H264)`.
- `DecodedFrame` fields are private; use `image()`, `image_view()`, `layout()`, `array_layer()`, `width()`, `height()`, `bit_depth()`, `sampleable()`, `plane_views()`.
- `decode_device_requirements` → `device_requirements`.
- Rate control is `RateControl`; `Encoder::submit` returns the next packet in decode order.

## Spike result

A scratch copy of `v4-core` with only the pixelforge revision changed (`cargo check -p nesrecon`) produces **18 errors**, all in `nesrecon` and all in the categories above. No type error from the binding change appears yet because the call that would expose it fails first.

The binding change is the real work. pixelforge v0.11+ depends on `pixelforge-ash` 0.38.1, aliased as `ash`. `nesrecon` owns the instance, device, swapchain and renderer through the `ash` git revision, and uses `ash-window` to create the Wayland surface. Once the 18 API errors are fixed, the surface path is where the two `ash` crates meet.

## Options

| Option | What it costs | What it buys |
|---|---|---|
| A. Port to v0.14.1 now | Switch `nesrecon`/`nesvideo` to `pixelforge-ash`; replace `ash-window` with a small Wayland-surface helper against the same binding; fix the 18 API sites. Probably a day of mechanical work plus a decode/encode probe. | Current decode path, H.265/AV1 Vulkan decode, queue correctness, live rate changes. |
| B. Stay on v0.9.1 until after the v4 wire | No work now; the v2 decode path already works through VA-API for H.265/AV1. | Keeps the wire work moving; the port does not block it. |
| C. Bump to v0.10.x only | Small API delta, but still misses H.265/AV1 decode and the queue work. | Little gain for the churn. |

## Recommendation

A, before the v4 wire, as agreed. The spike says the API delta is bounded; the binding unification is the part to plan for, not discover mid-port. The port should land as its own change with a standalone decode/encode probe on `nestripc-1`, so a wire regression and a codec regression cannot be confused.

## Result (2026-12-03)

The port is in and working.

- `nesrecon` decodes H.264 with pixelforge v0.14.1 on the renderer's shared device. A 60 fps session with audio was verified after the change.
- `DecodedFrame` accessors, `DecodeConfig::new`, `build_from_existing`, `device_requirements` and the private-field changes are applied.
- `ash-window` is gone. Surface creation and the required instance extensions are written against `raw-window-handle`, because `ash-window` is tied to the crates.io `ash` and the client now needs handles from `pixelforge-ash`.
- `pixelforge-ash` is a separate package even though it is the same ash revision. `nesrecon` converts raw handles at the decode boundary rather than forcing every crate — including host `nescapture` and `nespyro`, which share the device through a different pixelforge fork — onto the new binding.
- The renderer probes H.264, H.265 and AV1 separately and claims only what that device answered for. H.264 and H.265 both decode through Vulkan Video at 60 fps on `nestripc-1`.
- AV1 on this RADV device is the exception. `vkGetPhysicalDeviceVideoCapabilitiesKHR` returns `decodeFlags=0x2` (DPB and output distinct) and no `DPB_AND_OUTPUT_COINCIDE` bit, so pixelforge v0.14.1's AV1 session refuses the device. The client falls back to VA-API for AV1, refuses the Vulkan decoder for the rest of the process, and continues at 60 fps.

`cargo check --workspace` and `cargo test --workspace` are green.

### AV1 capability probe

`vulkaninfo` on `nestripc-1`:

- driver: RADV, Mesa 27.0.0-devel (git-be9c2e25f1), API 1.4.368
- device: AMD Radeon RX 9060 XT (RADV GFX1200)
- extensions include `VK_KHR_video_decode_av1` revision 1 and the AV1 Main 8-bit profile

A direct `vkGetPhysicalDeviceVideoCapabilitiesKHR` query for AV1 Main 8-bit returns:

```text
AMD Radeon RX 9060 XT (RADV GFX1200): result=0 decodeFlags=0x2 (coincide=0) maxLevel=17
```

Pixelforge's `decoder/av1/session.rs` requires `plan.coincide` and otherwise returns `NoSuitableDevice("AV1 decode: needs a device whose DPB and output images coincide")`. Its comment says `show_existing_frame` needs the DPB slot handed out directly. Supporting distinct output there is an upstream change; until then AV1 uses VA-API on this device.

