//! A blue-noise tile, generated at startup by void-and-cluster.
//!
//! Dither and grain both need a per-pixel random value, and *which* random
//! matters more than people expect. White noise spreads its energy evenly across
//! all spatial frequencies, including the low ones the eye is most sensitive to,
//! so it is visible at amplitudes where blue noise is not. Blue noise puts its
//! energy where contrast sensitivity has already fallen off. At the amplitudes
//! used here — one or two least-significant bits — that is the difference
//! between texture you cannot see and texture you can.
//!
//! Generated rather than embedded: a 64x64 tile takes a few milliseconds to
//! build, which is nothing next to swapchain creation, and it keeps a binary
//! blob out of the tree. Generation is deterministic, so every run and every
//! machine gets the same tile.
//!
//! Not a general-purpose noise utility. It produces one tile, in one size, for
//! the two passes that need it.

use anyhow::{Context, Result};
use ash::vk;

use crate::vulkan::{
    VkCtx, allocate_command_buffer, begin_command_buffer, create_buffer, create_image,
    create_image_view, end_command_buffer, submit_and_wait,
};

/// Edge length of the tile. Tiles seamlessly, so the shader wraps with a mask.
pub(crate) const TILE: usize = 64;
const N: usize = TILE * TILE;

/// Standard deviation of the energy kernel, in pixels. Ulichney's value; it
/// sets the scale of "clustered" and so the frequency the spectrum peaks at.
const SIGMA: f32 = 1.5;
/// Kernel radius. Beyond three sigma the Gaussian contributes nothing that
/// changes a ranking, and truncating keeps the incremental update cheap.
const RADIUS: i32 = 5;

/// A tile of blue noise, as ranks in `0..N` normalised to `[0, 1)`.
pub(crate) struct BlueNoise {
    /// Row-major `TILE * TILE`, each value in `[0, 1)`.
    values: Vec<f32>,
}

impl BlueNoise {
    /// Build the tile. Deterministic: no clock, no entropy source.
    pub(crate) fn generate() -> Self {
        let ranks = void_and_cluster();
        let values = ranks.iter().map(|&r| r as f32 / N as f32).collect();
        Self { values }
    }

    /// The tile as bytes, for upload as an `R8_UNORM` texture.
    ///
    /// Eight bits is ample: the values drive a sub-LSB perturbation, so the
    /// quantisation of the noise itself is far below anything it perturbs.
    pub(crate) fn to_r8(&self) -> Vec<u8> {
        self.values
            .iter()
            .map(|&v| (v * 255.0 + 0.5) as u8)
            .collect()
    }

    #[cfg(test)]
    fn values(&self) -> &[f32] {
        &self.values
    }
}

/// Wrapping index. The tile repeats across the screen, so its own statistics
/// have to be toroidal or the seams show.
fn idx(x: i32, y: i32) -> usize {
    let t = TILE as i32;
    let xw = x.rem_euclid(t) as usize;
    let yw = y.rem_euclid(t) as usize;
    yw * TILE + xw
}

/// Add or remove one point's Gaussian footprint from the energy field.
///
/// Incremental, because recomputing the whole field per step would be `N`
/// times more work for the same answer.
fn splat(energy: &mut [f32], pos: usize, sign: f32, kernel: &[f32]) {
    let cx = (pos % TILE) as i32;
    let cy = (pos / TILE) as i32;
    let mut k = 0usize;
    for dy in -RADIUS..=RADIUS {
        for dx in -RADIUS..=RADIUS {
            energy[idx(cx + dx, cy + dy)] += sign * kernel[k];
            k += 1;
        }
    }
}

fn gaussian_kernel() -> Vec<f32> {
    let mut k = Vec::with_capacity(((2 * RADIUS + 1) * (2 * RADIUS + 1)) as usize);
    for dy in -RADIUS..=RADIUS {
        for dx in -RADIUS..=RADIUS {
            let d2 = (dx * dx + dy * dy) as f32;
            k.push((-d2 / (2.0 * SIGMA * SIGMA)).exp());
        }
    }
    k
}

/// The densest point among those currently set.
fn tightest_cluster(energy: &[f32], set: &[bool]) -> usize {
    let mut best = usize::MAX;
    let mut best_e = f32::NEG_INFINITY;
    for i in 0..N {
        if set[i] && energy[i] > best_e {
            best_e = energy[i];
            best = i;
        }
    }
    best
}

/// The emptiest point among those currently unset.
fn largest_void(energy: &[f32], set: &[bool]) -> usize {
    let mut best = usize::MAX;
    let mut best_e = f32::INFINITY;
    for i in 0..N {
        if !set[i] && energy[i] < best_e {
            best_e = energy[i];
            best = i;
        }
    }
    best
}

/// Ulichney's void-and-cluster, producing a rank in `0..N` for every pixel.
fn void_and_cluster() -> Vec<usize> {
    let kernel = gaussian_kernel();
    let mut energy = vec![0.0f32; N];
    let mut set = vec![false; N];

    // A deterministic starting pattern. xorshift32 rather than a dependency;
    // the only property required of it is that it is the same every run.
    let mut state = 0x2545_F491u32;
    let mut rng = move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };

    let initial = N / 10;
    let mut placed = 0usize;
    while placed < initial {
        let i = (rng() as usize) % N;
        if !set[i] {
            set[i] = true;
            splat(&mut energy, i, 1.0, &kernel);
            placed += 1;
        }
    }

    // Tighten: move the tightest cluster into the largest void until doing so
    // would undo itself. This is what turns an arbitrary pattern into a
    // well-spread prototype, and everything after it inherits that spread.
    loop {
        let c = tightest_cluster(&energy, &set);
        set[c] = false;
        splat(&mut energy, c, -1.0, &kernel);
        let v = largest_void(&energy, &set);
        if v == c {
            set[c] = true;
            splat(&mut energy, c, 1.0, &kernel);
            break;
        }
        set[v] = true;
        splat(&mut energy, v, 1.0, &kernel);
    }

    let mut rank = vec![0usize; N];
    let prototype = set.clone();

    // Phase 1: strip the prototype back to nothing, ranking downwards.
    let mut working = set.clone();
    let mut working_energy = energy.clone();
    for r in (0..initial).rev() {
        let c = tightest_cluster(&working_energy, &working);
        working[c] = false;
        splat(&mut working_energy, c, -1.0, &kernel);
        rank[c] = r;
    }

    // Phase 2: fill from the prototype to half, ranking upwards.
    let mut working = prototype.clone();
    let mut working_energy = energy.clone();
    for r in initial..N {
        let v = largest_void(&working_energy, &working);
        working[v] = true;
        splat(&mut working_energy, v, 1.0, &kernel);
        rank[v] = r;
    }

    rank
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gaussian-filtered local density of a binary pattern. Reuses the same
    /// kernel the generator ranks with, so this measures the property the
    /// algorithm is actually trying to produce.
    fn density_variance(set: &[bool]) -> f32 {
        let kernel = gaussian_kernel();
        let mut energy = vec![0.0f32; N];
        for (i, &on) in set.iter().enumerate() {
            if on {
                splat(&mut energy, i, 1.0, &kernel);
            }
        }
        let mean = energy.iter().sum::<f32>() / N as f32;
        energy.iter().map(|e| (e - mean) * (e - mean)).sum::<f32>() / N as f32
    }

    #[test]
    fn ranks_are_a_permutation() {
        let ranks = void_and_cluster();
        let mut seen = vec![false; N];
        for &r in &ranks {
            assert!(r < N, "rank {r} out of range");
            assert!(!seen[r], "rank {r} assigned twice");
            seen[r] = true;
        }
        assert!(seen.iter().all(|&s| s), "some rank never assigned");
    }

    #[test]
    fn values_fill_the_unit_interval() {
        let bn = BlueNoise::generate();
        let v = bn.values();
        assert_eq!(v.len(), N);
        assert_eq!(v.iter().cloned().fold(f32::INFINITY, f32::min), 0.0);
        assert!(v.iter().cloned().fold(0.0f32, f32::max) < 1.0);
    }

    #[test]
    fn generation_is_deterministic() {
        assert_eq!(BlueNoise::generate().to_r8(), BlueNoise::generate().to_r8());
    }

    #[test]
    fn r8_upload_is_one_byte_per_texel() {
        assert_eq!(BlueNoise::generate().to_r8().len(), TILE * TILE);
    }

    /// The whole reason this module exists. Thresholded at half, blue noise
    /// spreads its points evenly — so its filtered local density barely varies.
    /// White noise clumps, and clumps are what the eye picks out at low
    /// amplitude. If this ratio ever collapses toward 1, the generator has
    /// stopped producing blue noise and become an expensive `rand()`.
    #[test]
    fn local_density_is_far_more_uniform_than_white_noise() {
        let bn = BlueNoise::generate();
        let blue: Vec<bool> = bn.values().iter().map(|&v| v < 0.5).collect();

        let mut state = 0x9E37_79B9u32;
        let white: Vec<bool> = (0..N)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state & 1 == 0
            })
            .collect();

        // Same fill rate, or the comparison is measuring density, not spread.
        let blue_on = blue.iter().filter(|&&b| b).count();
        assert_eq!(blue_on, N / 2, "threshold should halve a rank permutation");

        let blue_var = density_variance(&blue);
        let white_var = density_variance(&white);
        assert!(
            blue_var * 4.0 < white_var,
            "blue variance {blue_var} is not decisively below white {white_var}"
        );
    }
}

/// The tile's bytes, generated once per process.
///
/// Generation costs a few milliseconds and the result is deterministic, so
/// every pass that wants noise can have the same tile without paying for it
/// again. The GPU-side texture is per pass; at four kilobytes that is not worth
/// sharing.
pub(crate) fn tile_bytes() -> &'static [u8] {
    static TILE_BYTES: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    TILE_BYTES.get_or_init(|| BlueNoise::generate().to_r8())
}

/// A `TILE`x`TILE` `R8_UNORM` image holding [`tile_bytes`], ready to bind.
///
/// Read with `textureLoad` at integer coordinates masked to the tile, so no
/// sampler is involved and no filtering can blur the noise into something with
/// a different spectrum than the one that was generated.
pub(crate) struct BlueNoiseTexture {
    pub(crate) image: vk::Image,
    pub(crate) view: vk::ImageView,
    memory: vk::DeviceMemory,
}

impl BlueNoiseTexture {
    pub(crate) fn new(ctx: &VkCtx) -> Result<Self> {
        let bytes = tile_bytes();
        let dim = TILE as u32;

        let (image, memory) = create_image(
            &ctx.device,
            &ctx.instance,
            ctx.pdevice,
            dim,
            dim,
            vk::Format::R8_UNORM,
            vk::ImageTiling::OPTIMAL,
            vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )?;
        let view = create_image_view(
            &ctx.device,
            image,
            vk::Format::R8_UNORM,
            vk::ImageAspectFlags::COLOR,
        )?;

        let (staging, staging_mem) = create_buffer(
            &ctx.device,
            &ctx.instance,
            ctx.pdevice,
            bytes.len() as u64,
            vk::BufferUsageFlags::TRANSFER_SRC,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;
        unsafe {
            let ptr = ctx
                .device
                .map_memory(
                    staging_mem,
                    0,
                    bytes.len() as u64,
                    vk::MemoryMapFlags::empty(),
                )
                .context("map blue noise staging")?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
            ctx.device.unmap_memory(staging_mem);
        }

        let cmd = allocate_command_buffer(&ctx.device, ctx.command_pool)?;
        begin_command_buffer(&ctx.device, cmd)?;
        let sub = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        let to_dst = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
            .dst_stage_mask(vk::PipelineStageFlags2::TRANSFER)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .image(image)
            .subresource_range(sub);
        unsafe {
            ctx.device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&to_dst)),
            );
            ctx.device.cmd_copy_buffer_to_image(
                cmd,
                staging,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                std::slice::from_ref(
                    &vk::BufferImageCopy::default()
                        .image_subresource(
                            vk::ImageSubresourceLayers::default()
                                .aspect_mask(vk::ImageAspectFlags::COLOR)
                                .layer_count(1),
                        )
                        .image_extent(vk::Extent3D {
                            width: dim,
                            height: dim,
                            depth: 1,
                        }),
                ),
            );
        }
        let to_read = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_READ)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image(image)
            .subresource_range(sub);
        unsafe {
            ctx.device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default()
                    .image_memory_barriers(std::slice::from_ref(&to_read)),
            )
        };
        end_command_buffer(&ctx.device, cmd)?;
        submit_and_wait(&ctx.device, ctx.graphics_queue, &ctx.queue_lock, cmd)?;
        unsafe {
            ctx.device.free_command_buffers(ctx.command_pool, &[cmd]);
            ctx.device.destroy_buffer(staging, None);
            ctx.device.free_memory(staging_mem, None);
        }

        Ok(Self {
            image,
            view,
            memory,
        })
    }

    pub(crate) fn destroy(&self, ctx: &VkCtx) {
        unsafe {
            ctx.device.destroy_image_view(self.view, None);
            ctx.device.destroy_image(self.image, None);
            ctx.device.free_memory(self.memory, None);
        }
    }
}
