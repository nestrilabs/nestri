//! Reading the reconstruction's own output back to the host.
//!
//! 0025: every component carries its own benchmark. The thing 0038's terms are
//! computed on is the image this crate produced, so this crate is what reads it
//! back — not the host application, which would otherwise have to be handed a
//! `VkImage` and the layout rules that go with it.
//!
//! This is deliberately the slow, obvious implementation: it waits for the
//! device to go idle, copies with its own submit, and waits again. A corpus run
//! is paced by `--file-fps 0` (lockstep) and judged on the pixels, not on the
//! clock, so a stall here costs nothing we are measuring. Do not reach for this
//! on a live session.

use anyhow::{Context, Result};
use ash::vk;

use crate::vulkan::{
    VkCtx, allocate_command_buffer, begin_command_buffer, end_command_buffer, submit_and_wait,
};

/// One frame of reconstruction output, on the host, as tightly packed RGBA8.
pub struct FrameDump {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, R,G,B,A per pixel, row-major, no padding.
    pub rgba: Vec<u8>,
}

impl FrameDump {
    /// Serialise as a binary PPM (P6): a 15-byte-ish ASCII header then RGB
    /// triplets. Chosen over PNG because it needs no dependency and no
    /// compressor to be byte-exact, and `ffmpeg -i frame_%06d.ppm` reads it.
    /// Alpha is dropped; nothing in the chain writes a meaningful alpha.
    pub fn to_ppm(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(20 + (self.width * self.height * 3) as usize);
        out.extend_from_slice(format!("P6\n{} {}\n255\n", self.width, self.height).as_bytes());
        for px in self.rgba.chunks_exact(4) {
            out.extend_from_slice(&px[..3]);
        }
        out
    }
}

/// How one pixel of a readback source is laid out.
///
/// This is an exhaustive match rather than a "does it look like BGRA" guess.
/// The previous version tested for BGRA orderings on the belief that passes are
/// created with the swapchain format; they are not, they allocate
/// [`PASS_FORMAT`]. A silent wrong answer here swaps channels or misreads
/// stride on every frame of a corpus and nothing downstream can tell.
enum SourceFormat {
    /// Eight bits per channel, R first. What the passes used to allocate.
    Rgba8,
    /// IEEE 754 binary16 per channel, R first. What [`PASS_FORMAT`] is now.
    Rgba16F,
}

impl SourceFormat {
    fn of(fmt: vk::Format) -> Result<Self> {
        match fmt {
            vk::Format::R8G8B8A8_UNORM => Ok(SourceFormat::Rgba8),
            vk::Format::R16G16B16A16_SFLOAT => Ok(SourceFormat::Rgba16F),
            other => anyhow::bail!(
                "readback of {other:?}, which this does not know how to widen. \
                 Add it here rather than guessing at the layout."
            ),
        }
    }

    fn bytes_per_pixel(&self) -> u64 {
        match self {
            SourceFormat::Rgba8 => 4,
            SourceFormat::Rgba16F => 8,
        }
    }

    /// Widen `raw` to tightly packed 8-bit RGBA.
    ///
    /// Eight bits is the right width for the output even though the source may
    /// be wider: the reference frames a dump is compared against are 8-bit PPMs
    /// from ffmpeg, and the display is 8-bit. Float intermediates exist to stop
    /// the *chain* from quantising between passes, not to produce an HDR dump —
    /// that would be a different output format and a different reference.
    fn to_rgba8(&self, raw: &[u8]) -> Vec<u8> {
        match self {
            SourceFormat::Rgba8 => raw.to_vec(),
            SourceFormat::Rgba16F => raw
                .chunks_exact(2)
                .map(|c| {
                    let v = super::half_float::F16::from_bits(u16::from_le_bytes([c[0], c[1]]))
                        .to_f32();
                    // Out-of-range values are exactly what half float was added
                    // to carry; clamping here is the same thing the display
                    // would do, applied once, at the end.
                    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
                })
                .collect(),
        }
    }
}

/// Copy `image` (expected to be in `SHADER_READ_ONLY_OPTIMAL`, which is where
/// every pass leaves its output) into host memory as RGBA8.
pub fn read_image_rgba(
    ctx: &VkCtx,
    image: vk::Image,
    width: u32,
    height: u32,
    fmt: vk::Format,
) -> Result<FrameDump> {
    let src = SourceFormat::of(fmt)?;
    let raw = read_image_raw(ctx, image, width, height, fmt)?;
    Ok(FrameDump {
        width,
        height,
        rgba: src.to_rgba8(&raw),
    })
}

/// The same copy, stopping before anything is widened or narrowed.
///
/// What a probe wants: the values the chain actually produced, at the width it
/// produced them. [`read_image_rgba`] quantises to eight bits on the way out,
/// which is the one thing a question about float range must not do.
pub fn read_image_raw(
    ctx: &VkCtx,
    image: vk::Image,
    width: u32,
    height: u32,
    fmt: vk::Format,
) -> Result<Vec<u8>> {
    tracing::debug!(?fmt, width, height, "readback");
    let src = SourceFormat::of(fmt)?;
    let bytes = (width as u64) * (height as u64) * src.bytes_per_pixel();
    anyhow::ensure!(bytes > 0, "readback of a zero-sized image");

    // The chain's compute dispatch for this frame was recorded into the frame's
    // command buffer, which render_frame submits without waiting. Our copy is a
    // separate submit, and Vulkan orders nothing between submits, so the only
    // honest synchronisation available here is a device-wide wait.
    ctx.wait_idle()
        .context("device_wait_idle before readback")?;

    let (buffer, memory) = crate::vulkan::create_buffer(
        &ctx.device,
        &ctx.instance,
        ctx.pdevice,
        bytes,
        vk::BufferUsageFlags::TRANSFER_DST,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    )
    .context("readback staging buffer")?;

    let result = (|| -> Result<Vec<u8>> {
        let cmd = allocate_command_buffer(&ctx.device, ctx.command_pool)?;
        begin_command_buffer(&ctx.device, cmd)?;

        let sub = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);

        let to_src = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
            .src_access_mask(vk::AccessFlags2::MEMORY_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::COPY)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)
            .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .image(image)
            .subresource_range(sub);
        let dep =
            vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&to_src));
        unsafe { ctx.device.cmd_pipeline_barrier2(cmd, &dep) };

        let region = vk::BufferImageCopy::default()
            .buffer_offset(0)
            .buffer_row_length(width)
            .buffer_image_height(height)
            .image_subresource(
                vk::ImageSubresourceLayers::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .layer_count(1),
            )
            .image_extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            });
        unsafe {
            ctx.device.cmd_copy_image_to_buffer(
                cmd,
                image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                buffer,
                std::slice::from_ref(&region),
            )
        };

        // Put it back the way we found it. The next frame's blit samples this
        // image and does not transition it itself.
        let back = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COPY)
            .src_access_mask(vk::AccessFlags2::TRANSFER_READ)
            .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
            .dst_access_mask(vk::AccessFlags2::MEMORY_READ)
            .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image(image)
            .subresource_range(sub);
        let dep = vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&back));
        unsafe { ctx.device.cmd_pipeline_barrier2(cmd, &dep) };

        end_command_buffer(&ctx.device, cmd)?;
        submit_and_wait(&ctx.device, ctx.graphics_queue, &ctx.queue_lock, cmd)
            .context("readback submit")?;
        unsafe { ctx.device.free_command_buffers(ctx.command_pool, &[cmd]) };

        let mut raw = vec![0u8; bytes as usize];
        unsafe {
            let ptr = ctx
                .device
                .map_memory(memory, 0, bytes, vk::MemoryMapFlags::empty())
                .context("map readback memory")? as *const u8;
            std::ptr::copy_nonoverlapping(ptr, raw.as_mut_ptr(), bytes as usize);
            ctx.device.unmap_memory(memory);
        }

        Ok(raw)
    })();

    unsafe {
        ctx.device.destroy_buffer(buffer, None);
        ctx.device.free_memory(memory, None);
    }

    result
}

// ── What the chain actually produced ─────────────────────────────────────────

/// Decode a PQ (SMPTE ST 2084) code value to absolute luminance in nits.
///
/// The inverse of what the stream encoded. Nits are the only units in which
/// "the blacks are grey" is a checkable claim rather than an impression: a
/// black that reads 0.05 nits is right and the display is lifting it, a black
/// that reads 4 nits is in the picture.
pub fn pq_to_nits(code: f32) -> f32 {
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 4096.0 * 128.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 4096.0 * 32.0;
    const C3: f32 = 2392.0 / 4096.0 * 32.0;
    let e = code.clamp(0.0, 1.0).powf(1.0 / M2);
    let num = (e - C1).max(0.0);
    let den = C2 - C3 * e;
    if den <= 0.0 {
        return 10_000.0;
    }
    (num / den).powf(1.0 / M1) * 10_000.0
}

/// Where a frame's values sit, as the distribution rather than the extremes.
///
/// Percentiles rather than min and max alone: one stuck pixel at zero would
/// say the blacks are fine when the whole shadow end is lifted, and one
/// specular highlight would say the picture reaches peak brightness when
/// nothing else does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SignalStats {
    pub min: f32,
    pub p1: f32,
    pub median: f32,
    pub p99: f32,
    pub max: f32,
}

/// Summarise the colour components of a tightly packed RGBA half-float image.
///
/// Alpha is skipped: it is 1.0 everywhere and would drag every percentile
/// towards white.
pub fn signal_stats(raw: &[u8]) -> Option<SignalStats> {
    let mut values: Vec<f32> = raw
        .as_chunks::<8>()
        .0
        .iter()
        .flat_map(|texel| {
            (0..3).map(move |c| {
                super::half_float::F16::from_bits(u16::from_le_bytes([
                    texel[c * 2],
                    texel[c * 2 + 1],
                ]))
                .to_f32()
            })
        })
        .filter(|v| v.is_finite())
        .collect();
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let at = |q: f64| values[((values.len() - 1) as f64 * q) as usize];
    Some(SignalStats {
        min: values[0],
        p1: at(0.01),
        median: at(0.5),
        p99: at(0.99),
        max: values[values.len() - 1],
    })
}

#[cfg(test)]
mod signal_tests {
    use super::{pq_to_nits, signal_stats};

    fn half(v: f32) -> [u8; 2] {
        let bits = v.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
        let mant = ((bits >> 13) & 0x3ff) as u16;
        if v == 0.0 {
            sign.to_le_bytes()
        } else {
            (sign | ((exp as u16) << 10) | mant).to_le_bytes()
        }
    }

    /// The anchors of ST 2084. These are what make the reported nits readable
    /// rather than a second set of code values with a different name.
    #[test]
    fn the_curve_hits_its_defined_points() {
        assert!(pq_to_nits(0.0).abs() < 1e-3, "{}", pq_to_nits(0.0));
        assert!(
            (pq_to_nits(1.0) - 10_000.0).abs() < 1.0,
            "{}",
            pq_to_nits(1.0)
        );
        // 100 nits, the SDR reference, sits a little over half way up -- which
        // is the whole reason PQ exists and why a linear reading of these
        // numbers is so misleading.
        let mid = pq_to_nits(0.5081);
        assert!((mid - 100.0).abs() < 2.0, "{mid}");
    }

    /// A black level is the claim being checked, so the bottom of the curve
    /// has to be right where it is least forgiving.
    #[test]
    fn near_black_decodes_to_near_nothing() {
        assert!(pq_to_nits(0.01) < 0.01, "{}", pq_to_nits(0.01));
        assert!(pq_to_nits(0.0625) < 0.15, "{}", pq_to_nits(0.0625));
    }

    /// Out-of-range input is clamped rather than turned into a NaN that
    /// silently poisons a log line.
    #[test]
    fn nothing_outside_the_range_produces_a_nan() {
        assert!(pq_to_nits(-0.5).is_finite());
        assert!(pq_to_nits(2.0).is_finite());
    }

    /// Percentiles, not extremes: one stuck black pixel must not report that
    /// the shadows are fine when everything else is lifted.
    #[test]
    fn one_outlier_does_not_set_the_percentile() {
        let mut raw = Vec::new();
        for i in 0..300 {
            let v = if i == 0 { 0.0 } else { 0.30 };
            for _ in 0..3 {
                raw.extend_from_slice(&half(v));
            }
            raw.extend_from_slice(&half(1.0));
        }
        let stats = signal_stats(&raw).unwrap();
        assert_eq!(stats.min, 0.0);
        assert!((stats.p1 - 0.30).abs() < 1e-3, "{}", stats.p1);
        assert!((stats.median - 0.30).abs() < 1e-3);
    }

    /// Alpha is 1.0 everywhere and would drag every percentile towards white.
    #[test]
    fn alpha_is_left_out() {
        let mut raw = Vec::new();
        for _ in 0..4 {
            for _ in 0..3 {
                raw.extend_from_slice(&half(0.25));
            }
            raw.extend_from_slice(&half(1.0));
        }
        let stats = signal_stats(&raw).unwrap();
        assert_eq!(stats.max, 0.25);
    }

    /// The shape of the poisoning the peak guard exists for: an sRGB frame
    /// read as PQ puts white at 1.0, and 1.0 in PQ is the whole ten thousand
    /// nits. Well past any mastering display ever built, which is what makes
    /// it recognisable as not being a measurement.
    #[test]
    fn a_full_scale_signal_is_the_top_of_the_pq_range() {
        assert!((pq_to_nits(1.0) - 10_000.0).abs() < 1.0);
        assert!(pq_to_nits(1.0) > super::super::PLAUSIBLE_PEAK_NITS);
        // And the brightest thing a real stream was measured carrying is well
        // inside it, so the guard costs nothing real.
        assert!(pq_to_nits(0.7178) < super::super::PLAUSIBLE_PEAK_NITS);
    }

    #[test]
    fn an_empty_image_reads_as_nothing() {
        assert!(signal_stats(&[]).is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both halves of the buffer size calculation in one place: get this wrong
    /// and the staging buffer is the wrong size, which reads as torn or
    /// half-black frames rather than as an error.
    #[test]
    fn bytes_per_pixel_matches_the_format() {
        assert_eq!(
            SourceFormat::of(vk::Format::R8G8B8A8_UNORM)
                .unwrap()
                .bytes_per_pixel(),
            4
        );
        assert_eq!(
            SourceFormat::of(vk::Format::R16G16B16A16_SFLOAT)
                .unwrap()
                .bytes_per_pixel(),
            8
        );
    }

    /// A format nobody taught it about must be an error, not a guess. The old
    /// code guessed, and the guess was wrong in a way no metric could see.
    #[test]
    fn unknown_format_refuses() {
        assert!(SourceFormat::of(vk::Format::B8G8R8A8_UNORM).is_err());
        assert!(SourceFormat::of(vk::Format::A2B10G10R10_UNORM_PACK32).is_err());
    }

    #[test]
    fn rgba8_passes_through_untouched() {
        let raw = vec![1u8, 2, 3, 255, 250, 128, 0, 255];
        assert_eq!(
            SourceFormat::of(vk::Format::R8G8B8A8_UNORM)
                .unwrap()
                .to_rgba8(&raw),
            raw
        );
    }

    #[test]
    fn half_float_widens_and_clamps() {
        // 0.0, 1.0, 0.5, and 2.0 — the last standing in for the sharpening
        // overshoot that 8-bit intermediates used to clip.
        let halves: [u16; 4] = [0x0000, 0x3c00, 0x3800, 0x4000];
        let raw: Vec<u8> = halves.iter().flat_map(|h| h.to_le_bytes()).collect();
        assert_eq!(
            SourceFormat::of(vk::Format::R16G16B16A16_SFLOAT)
                .unwrap()
                .to_rgba8(&raw),
            vec![0, 255, 128, 255]
        );
    }

    /// Negative values reach here too — CAS's undershoot can go below zero when
    /// the intermediates are float. They must floor at 0, not wrap to 255.
    #[test]
    fn negatives_floor_rather_than_wrap() {
        let raw: Vec<u8> = [0xbc00u16, 0x8000]
            .iter()
            .flat_map(|h| h.to_le_bytes())
            .collect();
        assert_eq!(
            SourceFormat::of(vk::Format::R16G16B16A16_SFLOAT)
                .unwrap()
                .to_rgba8(&raw),
            vec![0, 0]
        );
    }

    #[test]
    fn ppm_drops_alpha_and_keeps_rgb() {
        let dump = FrameDump {
            width: 2,
            height: 1,
            rgba: vec![10, 20, 30, 255, 40, 50, 60, 255],
        };
        let ppm = dump.to_ppm();
        assert_eq!(&ppm[..11], b"P6\n2 1\n255\n");
        assert_eq!(&ppm[11..], &[10, 20, 30, 40, 50, 60]);
    }
}
