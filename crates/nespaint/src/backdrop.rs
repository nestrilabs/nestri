//! Backdrop blur: the passes that blur what is already drawn under a shape.
//!
//! After zui's wgpu renderer (`wgpu_renderer.rs`, Apache-2.0), on our own
//! device and in our own words. For each [`Backdrop`]:
//!
//! 1. Rendering stops. The region under the shape, grown by three sigma so the
//!    blur has something to pull in at its edges, is blitted out of the target
//!    into scratch image A — downsampled by up to 4×, because a wide Gaussian
//!    of a smaller picture looks the same and costs a sixteenth.
//! 2. A horizontal pass reads A and writes B; a vertical pass reads B and
//!    writes A. Each is a full-viewport draw over the region's part of the
//!    scratch.
//! 3. Rendering resumes on the target, loading what was there, and the blur
//!    is drawn back through the shape's rounded rectangle, upsampled.
//!
//! The scratch images are the target's format, so the blit converts nothing
//! and the passes reuse the painter's pipeline shape. They grow, never shrink.

use anyhow::{Context, Result};
use ash::vk;

use crate::painter::{Gpu, find_memory_type, pipeline};
use crate::scene::Backdrop;

const BLUR_VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/backdrop.vs_blur.spv"));
const BLUR_FS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/backdrop.fs_blur.spv"));
const COMPOSITE_VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/backdrop.vs_composite.spv"));
const COMPOSITE_FS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/backdrop.fs_composite.spv"));

/// Taps either side of the centre, at most, in scratch texels. Downsampling
/// keeps a real blur well under it: sigma 16 at scale 2 is 8 texels after a
/// 4× reduction, 24 taps a side.
const MAX_RADIUS: f32 = 64.0;

/// A colour target [`crate::Painter::render`] draws into. It must be in
/// `COLOR_ATTACHMENT_OPTIMAL` when handed over, is left there, and must have
/// been created with `TRANSFER_SRC` usage if the scene has a [`Backdrop`].
#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub image: vk::Image,
    pub view: vk::ImageView,
    pub extent: vk::Extent2D,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct BlurPush {
    direction: [f32; 2],
    texel: [f32; 2],
    uv_max: [f32; 2],
    sigma: f32,
    radius: f32,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct CompositePush {
    viewport: [f32; 2],
    _pad: [f32; 2],
    bounds: [f32; 4],
    radii: [f32; 4],
    exponent: f32,
    _pad2: [f32; 3],
    region: [f32; 4],
    uv_max: [f32; 2],
    _pad3: [f32; 2],
}

/// Where one backdrop's blur happens.
pub(crate) struct Plan {
    /// The region copied out of the target, in its pixels.
    region: vk::Rect2D,
    /// That region in the scratch, after downsampling.
    down: vk::Extent2D,
    sigma: f32,
    radius: f32,
}

impl Plan {
    /// `None` when the shape is off the target or the blur is nothing.
    pub(crate) fn new(b: &Backdrop, scale: f32, extent: vk::Extent2D) -> Option<Self> {
        let sigma_px = b.sigma * scale;
        if sigma_px <= 0.0 || b.bounds.size[0] <= 0.0 || b.bounds.size[1] <= 0.0 {
            return None;
        }
        let margin = 3.0 * sigma_px;
        let x0 = (b.bounds.origin[0] * scale - margin)
            .floor()
            .clamp(0.0, extent.width as f32);
        let y0 = (b.bounds.origin[1] * scale - margin)
            .floor()
            .clamp(0.0, extent.height as f32);
        let x1 = ((b.bounds.origin[0] + b.bounds.size[0]) * scale + margin)
            .ceil()
            .clamp(0.0, extent.width as f32);
        let y1 = ((b.bounds.origin[1] + b.bounds.size[1]) * scale + margin)
            .ceil()
            .clamp(0.0, extent.height as f32);
        let (w, h) = (x1 - x0, y1 - y0);
        if w < 1.0 || h < 1.0 {
            return None;
        }
        // zui's rule: one step of reduction per 8 px of sigma, up to 4×.
        let factor = (sigma_px / 8.0).clamp(1.0, 4.0);
        let down = vk::Extent2D {
            width: (w / factor).ceil().max(1.0) as u32,
            height: (h / factor).ceil().max(1.0) as u32,
        };
        let sigma = sigma_px / factor;
        Some(Self {
            region: vk::Rect2D {
                offset: vk::Offset2D {
                    x: x0 as i32,
                    y: y0 as i32,
                },
                extent: vk::Extent2D {
                    width: w as u32,
                    height: h as u32,
                },
            },
            down,
            sigma,
            radius: (3.0 * sigma).ceil().min(MAX_RADIUS),
        })
    }

    pub(crate) fn down(&self) -> vk::Extent2D {
        self.down
    }
}

struct Scratch {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
}

pub(crate) struct Blur {
    format: vk::Format,
    sampler: vk::Sampler,
    set_layout: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    /// `sets[0]` samples scratch A, `sets[1]` samples B.
    sets: [vk::DescriptorSet; 2],
    blur_layout: vk::PipelineLayout,
    composite_layout: vk::PipelineLayout,
    blur_pipeline: vk::Pipeline,
    composite_pipeline: vk::Pipeline,
    scratch: Option<([Scratch; 2], vk::Extent2D)>,
}

impl Blur {
    pub(crate) fn new(gpu: Gpu, format: vk::Format) -> Result<Self> {
        let device = gpu.device;
        unsafe {
            let sampler = device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )?;
            let binding = vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT);
            let set_layout = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default()
                    .bindings(std::slice::from_ref(&binding)),
                None,
            )?;
            let size = vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(2);
            let pool = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(2)
                    .pool_sizes(std::slice::from_ref(&size)),
                None,
            )?;
            let sets = device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(pool)
                    .set_layouts(&[set_layout, set_layout]),
            )?;
            let layout = |bytes: u32| {
                let push = vk::PushConstantRange::default()
                    .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
                    .size(bytes);
                device.create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default()
                        .set_layouts(std::slice::from_ref(&set_layout))
                        .push_constant_ranges(std::slice::from_ref(&push)),
                    None,
                )
            };
            let blur_layout = layout(size_of::<BlurPush>() as u32)?;
            let composite_layout = layout(size_of::<CompositePush>() as u32)?;
            let blur_pipeline = pipeline(
                device,
                blur_layout,
                format,
                BLUR_VS,
                BLUR_FS,
                c"vs_blur",
                c"fs_blur",
            )?;
            let composite_pipeline = pipeline(
                device,
                composite_layout,
                format,
                COMPOSITE_VS,
                COMPOSITE_FS,
                c"vs_composite",
                c"fs_composite",
            )?;
            Ok(Self {
                format,
                sampler,
                set_layout,
                pool,
                sets: [sets[0], sets[1]],
                blur_layout,
                composite_layout,
                blur_pipeline,
                composite_pipeline,
                scratch: None,
            })
        }
    }

    /// Make the scratch images at least `need`. Not while a frame that used
    /// them may still be executing — the same rule as `Painter::upload`.
    pub(crate) fn reserve(&mut self, gpu: Gpu, need: vk::Extent2D) -> Result<()> {
        if let Some((_, have)) = &self.scratch
            && have.width >= need.width
            && have.height >= need.height
        {
            return Ok(());
        }
        let size = match &self.scratch {
            Some((_, have)) => vk::Extent2D {
                width: have.width.max(need.width),
                height: have.height.max(need.height),
            },
            None => need,
        };
        // Round up so a panel growing by a pixel does not reallocate.
        let size = vk::Extent2D {
            width: size.width.next_multiple_of(64),
            height: size.height.next_multiple_of(64),
        };
        if let Some((old, _)) = self.scratch.take() {
            for s in old {
                unsafe { destroy(gpu.device, s) };
            }
        }
        let a = scratch(gpu, self.format, size)?;
        let b = scratch(gpu, self.format, size)?;
        for (set, view) in self.sets.iter().zip([a.view, b.view]) {
            let info = vk::DescriptorImageInfo::default()
                .sampler(self.sampler)
                .image_view(view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            let write = vk::WriteDescriptorSet::default()
                .dst_set(*set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(std::slice::from_ref(&info));
            unsafe { gpu.device.update_descriptor_sets(&[write], &[]) };
        }
        self.scratch = Some(([a, b], size));
        Ok(())
    }

    /// Steps 1 and 2: copy the region out and blur it into scratch A. Outside
    /// rendering; the target goes in and comes out `COLOR_ATTACHMENT_OPTIMAL`.
    ///
    /// # Safety
    /// `cmd` is recording and not inside rendering; [`Self::reserve`] has made
    /// room for `plan`.
    pub(crate) unsafe fn blur(
        &self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        target: &Target,
        plan: &Plan,
    ) {
        let Some(([a, b], size)) = &self.scratch else {
            return;
        };
        let r = plan.region;
        unsafe {
            barrier(
                device,
                cmd,
                target.image,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                vk::AccessFlags::TRANSFER_READ,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::TRANSFER,
            );
            barrier(
                device,
                cmd,
                a.image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::SHADER_READ,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::PipelineStageFlags::TRANSFER,
            );
            let layers = vk::ImageSubresourceLayers::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .layer_count(1);
            let blit = vk::ImageBlit::default()
                .src_subresource(layers)
                .src_offsets([
                    vk::Offset3D {
                        x: r.offset.x,
                        y: r.offset.y,
                        z: 0,
                    },
                    vk::Offset3D {
                        x: r.offset.x + r.extent.width as i32,
                        y: r.offset.y + r.extent.height as i32,
                        z: 1,
                    },
                ])
                .dst_subresource(layers)
                .dst_offsets([
                    vk::Offset3D::default(),
                    vk::Offset3D {
                        x: plan.down.width as i32,
                        y: plan.down.height as i32,
                        z: 1,
                    },
                ]);
            device.cmd_blit_image(
                cmd,
                target.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                a.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[blit],
                vk::Filter::LINEAR,
            );
            barrier(
                device,
                cmd,
                target.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::AccessFlags::TRANSFER_READ,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE | vk::AccessFlags::COLOR_ATTACHMENT_READ,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            );
            barrier(
                device,
                cmd,
                a.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
            );

            let texel = [1.0 / size.width as f32, 1.0 / size.height as f32];
            let uv_max = [
                plan.down.width as f32 * texel[0],
                plan.down.height as f32 * texel[1],
            ];
            // A → B across, then B → A down.
            for (src_set, dst, direction) in
                [(self.sets[0], b, [1.0, 0.0]), (self.sets[1], a, [0.0, 1.0])]
            {
                barrier(
                    device,
                    cmd,
                    dst.image,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    vk::AccessFlags::SHADER_READ,
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                );
                let area = vk::Rect2D::default().extent(plan.down);
                let attachment = vk::RenderingAttachmentInfo::default()
                    .image_view(dst.view)
                    .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .load_op(vk::AttachmentLoadOp::CLEAR)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .clear_value(vk::ClearValue {
                        color: vk::ClearColorValue { float32: [0.0; 4] },
                    });
                device.cmd_begin_rendering(
                    cmd,
                    &vk::RenderingInfo::default()
                        .render_area(area)
                        .layer_count(1)
                        .color_attachments(std::slice::from_ref(&attachment)),
                );
                device.cmd_set_viewport(
                    cmd,
                    0,
                    &[vk::Viewport::default()
                        .width(plan.down.width as f32)
                        .height(plan.down.height as f32)
                        .max_depth(1.0)],
                );
                device.cmd_set_scissor(cmd, 0, &[area]);
                device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.blur_pipeline);
                device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.blur_layout,
                    0,
                    &[src_set],
                    &[],
                );
                let push = BlurPush {
                    direction,
                    texel,
                    uv_max,
                    sigma: plan.sigma,
                    radius: plan.radius,
                };
                device.cmd_push_constants(
                    cmd,
                    self.blur_layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    bytemuck::bytes_of(&push),
                );
                device.cmd_draw(cmd, 4, 1, 0, 0);
                device.cmd_end_rendering(cmd);
                barrier(
                    device,
                    cmd,
                    dst.image,
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    vk::AccessFlags::SHADER_READ,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                );
            }
        }
    }

    /// Step 3: draw the blur back through the shape. Inside rendering on the
    /// target, under whatever scissor the caller set.
    ///
    /// # Safety
    /// `cmd` is inside rendering on `extent`'s target; [`Self::blur`] ran for
    /// `plan` since.
    pub(crate) unsafe fn composite(
        &self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        extent: vk::Extent2D,
        b: &Backdrop,
        plan: &Plan,
        scale: f32,
    ) {
        let Some((_, size)) = &self.scratch else {
            return;
        };
        let r = plan.region;
        let push = CompositePush {
            viewport: [extent.width as f32, extent.height as f32],
            _pad: [0.0; 2],
            bounds: [
                b.bounds.origin[0],
                b.bounds.origin[1],
                b.bounds.size[0],
                b.bounds.size[1],
            ]
            .map(|v| v * scale),
            radii: b.corners.radii.map(|v| v * scale),
            exponent: b.corners.exponent,
            _pad2: [0.0; 3],
            region: [
                r.offset.x as f32,
                r.offset.y as f32,
                r.extent.width as f32,
                r.extent.height as f32,
            ],
            uv_max: [
                plan.down.width as f32 / size.width as f32,
                plan.down.height as f32 / size.height as f32,
            ],
            _pad3: [0.0; 2],
        };
        unsafe {
            device.cmd_set_viewport(
                cmd,
                0,
                &[vk::Viewport::default()
                    .width(extent.width as f32)
                    .height(extent.height as f32)
                    .max_depth(1.0)],
            );
            device.cmd_bind_pipeline(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                self.composite_pipeline,
            );
            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                self.composite_layout,
                0,
                &[self.sets[0]],
                &[],
            );
            device.cmd_push_constants(
                cmd,
                self.composite_layout,
                vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                0,
                bytemuck::bytes_of(&push),
            );
            device.cmd_draw(cmd, 4, 1, 0, 0);
        }
    }

    /// # Safety
    /// Nothing recorded with these may still be executing.
    pub(crate) unsafe fn destroy(self, device: &ash::Device) {
        unsafe {
            if let Some((s, _)) = self.scratch {
                for s in s {
                    destroy(device, s);
                }
            }
            device.destroy_pipeline(self.blur_pipeline, None);
            device.destroy_pipeline(self.composite_pipeline, None);
            device.destroy_pipeline_layout(self.blur_layout, None);
            device.destroy_pipeline_layout(self.composite_layout, None);
            device.destroy_descriptor_pool(self.pool, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
            device.destroy_sampler(self.sampler, None);
        }
    }
}

fn scratch(gpu: Gpu, format: vk::Format, size: vk::Extent2D) -> Result<Scratch> {
    let device = gpu.device;
    unsafe {
        let image = device
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D {
                        width: size.width,
                        height: size.height,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(
                        vk::ImageUsageFlags::SAMPLED
                            | vk::ImageUsageFlags::COLOR_ATTACHMENT
                            | vk::ImageUsageFlags::TRANSFER_DST,
                    ),
                None,
            )
            .context("nespaint backdrop scratch")?;
        let req = device.get_image_memory_requirements(image);
        let memory = device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(find_memory_type(
                    gpu,
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::DEVICE_LOCAL,
                )?),
            None,
        )?;
        device.bind_image_memory(image, memory, 0)?;
        let view = device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(color_range()),
            None,
        )?;
        Ok(Scratch {
            image,
            memory,
            view,
        })
    }
}

unsafe fn destroy(device: &ash::Device, s: Scratch) {
    unsafe {
        device.destroy_image_view(s.view, None);
        device.destroy_image(s.image, None);
        device.free_memory(s.memory, None);
    }
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(1)
}

#[allow(clippy::too_many_arguments)]
unsafe fn barrier(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    old: vk::ImageLayout,
    new: vk::ImageLayout,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
    src_stage: vk::PipelineStageFlags,
    dst_stage: vk::PipelineStageFlags,
) {
    let b = vk::ImageMemoryBarrier::default()
        .image(image)
        .subresource_range(color_range())
        .old_layout(old)
        .new_layout(new)
        .src_access_mask(src_access)
        .dst_access_mask(dst_access)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
    unsafe {
        device.cmd_pipeline_barrier(
            cmd,
            src_stage,
            dst_stage,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[b],
        )
    };
}
