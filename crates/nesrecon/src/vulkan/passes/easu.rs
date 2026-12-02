use anyhow::Result;
use ash::vk;
use std::collections::HashMap;

use super::{
    PassFactory, PassType, PostProcessPass, fullscreen_pipeline, graphics_pass_set_layout,
    pass_descriptor_set, pass_pipeline_layout, pass_sampler, root_bytes, subresource_color,
};
use crate::vulkan::VkCtx;
use crate::vulkan::{create_image, create_image_view, shaders};

/// EASU's root, recomputed whenever the input or output size changes and copied
/// with the draw.
///
/// FSR1 derives four constant vectors; this filter reads only the first, so the
/// other three are not carried. They were computed and uploaded every resize
/// and never read.
#[repr(C)]
#[derive(Copy, Clone, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct EASURoot {
    con0: [f32; 4],
    output_resolution: [f32; 2],
    _pad: [f32; 2],
}

pub struct EASUPass {
    pipeline: vk::Pipeline,
    pipeline_layout: vk::PipelineLayout,
    set_layout: vk::DescriptorSetLayout,
    descriptor_set: vk::DescriptorSet,
    sampler: vk::Sampler,
    root: EASURoot,
    max_w: u32,
    max_h: u32,
    out_dims: (u32, u32),
    output_image: vk::Image,
    output_memory: vk::DeviceMemory,
    output_view: vk::ImageView,
    latency_ns: u64,
}

impl EASUPass {
    pub fn new(ctx: &VkCtx, surf_w: u32, surf_h: u32, _surface_format: vk::Format) -> Result<Self> {
        let set_layout = graphics_pass_set_layout(ctx)?;
        let pipeline_layout = pass_pipeline_layout(
            ctx,
            set_layout,
            vk::ShaderStageFlags::FRAGMENT,
            std::mem::size_of::<EASURoot>() as u32,
        )?;
        // NEAREST, where this pass used to create a LINEAR one. Nothing reads
        // through it either way — `easu_texel` loads exact texels, deliberately
        // — so this is the shared sampler rather than a second opinion about a
        // filter mode that is never applied.
        let sampler = pass_sampler(ctx)?;

        let pipeline = fullscreen_pipeline(
            ctx,
            pipeline_layout,
            &shaders::EASU_VS.words(),
            c"vs",
            &shaders::EASU_FS.words(),
            c"easu_fs",
            "easu",
        )?;

        let (output_image, output_memory) = create_image(
            &ctx.device,
            &ctx.instance,
            ctx.pdevice,
            surf_w.max(1),
            surf_h.max(1),
            super::PASS_FORMAT,
            vk::ImageTiling::OPTIMAL,
            vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::TRANSFER_SRC,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )?;
        let output_view = create_image_view(
            &ctx.device,
            output_image,
            super::PASS_FORMAT,
            vk::ImageAspectFlags::COLOR,
        )?;

        let descriptor_set = pass_descriptor_set(ctx, set_layout)?;

        Ok(Self {
            pipeline,
            pipeline_layout,
            set_layout,
            descriptor_set,
            sampler,
            root: EASURoot::default(),
            max_w: surf_w,
            max_h: surf_h,
            out_dims: (surf_w.max(1), surf_h.max(1)),
            output_image,
            output_memory,
            output_view,
            latency_ns: 0,
        })
    }

    fn compute_easu_root(in_w: f32, in_h: f32, out_w: f32, out_h: f32) -> EASURoot {
        EASURoot {
            con0: [
                in_w / out_w,
                in_h / out_h,
                0.5 * in_w / out_w - 0.5,
                0.5 * in_h / out_h - 0.5,
            ],
            output_resolution: [out_w, out_h],
            _pad: [0.0, 0.0],
        }
    }
}
impl PostProcessPass for EASUPass {
    fn prepare(&mut self, ctx: &VkCtx, input_view: vk::ImageView, input_w: u32, input_h: u32) {
        // Compute letterboxed output dimensions
        let in_aspect = input_w as f64 / input_h as f64;
        let surf_aspect = self.max_w as f64 / self.max_h as f64;
        self.out_dims = if in_aspect > surf_aspect {
            (self.max_w, (self.max_w as f64 / in_aspect) as u32)
        } else {
            ((self.max_h as f64 * in_aspect) as u32, self.max_h)
        };

        let (ow, oh) = self.out_dims;
        if ow == 0 || oh == 0 {
            return;
        }

        // Recreate output image if needed
        unsafe {
            ctx.device.destroy_image_view(self.output_view, None);
            ctx.device.destroy_image(self.output_image, None);
            ctx.device.free_memory(self.output_memory, None);
        }
        let (img, mem) = create_image(
            &ctx.device,
            &ctx.instance,
            ctx.pdevice,
            ow,
            oh,
            super::PASS_FORMAT,
            vk::ImageTiling::OPTIMAL,
            vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::SAMPLED
                | vk::ImageUsageFlags::TRANSFER_SRC,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .expect("easu recreate output");
        self.output_image = img;
        self.output_memory = mem;
        self.output_view = create_image_view(
            &ctx.device,
            img,
            super::PASS_FORMAT,
            vk::ImageAspectFlags::COLOR,
        )
        .expect("easu recreate view");

        self.root = Self::compute_easu_root(input_w as f32, input_h as f32, ow as f32, oh as f32);

        let input_info = vk::DescriptorImageInfo::default()
            .image_view(input_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let sampler_info = vk::DescriptorImageInfo::default().sampler(self.sampler);
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(self.descriptor_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(std::slice::from_ref(&input_info)),
            vk::WriteDescriptorSet::default()
                .dst_set(self.descriptor_set)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::SAMPLER)
                .image_info(std::slice::from_ref(&sampler_info)),
        ];
        unsafe { ctx.device.update_descriptor_sets(&writes, &[]) };
    }

    fn output_image(&self) -> vk::Image {
        self.output_image
    }

    fn output_image_view(&self) -> vk::ImageView {
        self.output_view
    }

    fn output_format(&self) -> vk::Format {
        super::PASS_FORMAT
    }

    fn output_dims(&self) -> (u32, u32) {
        self.out_dims
    }

    /// EASU has no tunable parameters: its root is derived entirely from the
    /// input and output sizes, in `prepare`.
    fn set_params(&mut self, _params: &HashMap<String, f64>) {}

    fn encode(&mut self, device: &ash::Device, cmd: vk::CommandBuffer) {
        let t0 = std::time::Instant::now();
        let (w, h) = self.out_dims;
        if w == 0 || h == 0 {
            return;
        }

        // Sync for color attachment write — the output may be in
        // SHADER_READ_ONLY_OPTIMAL from the previous frame's encode.
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
            .src_access_mask(vk::AccessFlags2::NONE)
            .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .image(self.output_image)
            .subresource_range(subresource_color());
        unsafe {
            let dep =
                vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&barrier));
            device.cmd_pipeline_barrier2(cmd, &dep);
        }

        let color_attachments = [vk::RenderingAttachmentInfo::default()
            .image_view(self.output_view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, 1.0],
                },
            })];

        let rendering_info = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D {
                    width: w,
                    height: h,
                },
            })
            .layer_count(1)
            .color_attachments(&color_attachments);

        unsafe {
            device.cmd_begin_rendering(cmd, &rendering_info);
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            let viewport = vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: w as f32,
                height: h as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            };
            device.cmd_set_viewport(cmd, 0, std::slice::from_ref(&viewport));
            let scissor = vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D {
                    width: w,
                    height: h,
                },
            };
            device.cmd_set_scissor(cmd, 0, std::slice::from_ref(&scissor));
            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline_layout,
                0,
                std::slice::from_ref(&self.descriptor_set),
                &[],
            );
            device.cmd_push_constants(
                cmd,
                self.pipeline_layout,
                vk::ShaderStageFlags::FRAGMENT,
                0,
                root_bytes(&self.root),
            );
            device.cmd_draw(cmd, 3, 1, 0, 0);
            device.cmd_end_rendering(cmd);
        }

        // Transition output to SHADER_READ_ONLY for next pass / blit
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .src_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_READ)
            .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image(self.output_image)
            .subresource_range(subresource_color());
        unsafe {
            let dep =
                vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&barrier));
            device.cmd_pipeline_barrier2(cmd, &dep);
        }

        self.latency_ns = t0.elapsed().as_nanos() as u64;
    }

    fn last_latency_ns(&self) -> u64 {
        self.latency_ns
    }

    fn rebind_input(&mut self, ctx: &VkCtx, input_view: vk::ImageView) {
        let input_info = vk::DescriptorImageInfo::default()
            .image_view(input_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let writes = [vk::WriteDescriptorSet::default()
            .dst_set(self.descriptor_set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .image_info(std::slice::from_ref(&input_info))];
        unsafe { ctx.device.update_descriptor_sets(&writes, &[]) };
    }

    fn destroy(&self, ctx: &VkCtx) {
        unsafe {
            let _ = ctx
                .device
                .free_descriptor_sets(ctx.descriptor_pool, &[self.descriptor_set]);
            ctx.device.destroy_pipeline(self.pipeline, None);
            ctx.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            ctx.device
                .destroy_descriptor_set_layout(self.set_layout, None);
            ctx.device.destroy_sampler(self.sampler, None);
            ctx.device.destroy_image_view(self.output_view, None);
            ctx.device.destroy_image(self.output_image, None);
            ctx.device.free_memory(self.output_memory, None);
        }
    }
}

pub struct EASUFactory;
impl PassFactory for EASUFactory {
    fn pass_type(&self) -> PassType {
        PassType::EASU
    }
    fn create(
        &self,
        ctx: &VkCtx,
        surf_w: u32,
        surf_h: u32,
        fmt: vk::Format,
    ) -> Result<Box<dyn PostProcessPass>> {
        Ok(Box::new(EASUPass::new(ctx, surf_w, surf_h, fmt)?))
    }
}
