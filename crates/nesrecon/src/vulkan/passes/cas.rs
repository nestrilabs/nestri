use anyhow::Result;
use ash::vk;
use std::collections::HashMap;

use super::{
    PassFactory, PassType, PostProcessPass, fullscreen_pipeline, graphics_pass_set_layout,
    pass_descriptor_set, pass_pipeline_layout, pass_sampler, root_bytes, subresource_color,
};
use crate::vulkan::VkCtx;
use crate::vulkan::{create_image, create_image_view, shaders};

/// CAS's root. Copied with the draw; nothing owns it between frames but this
/// struct.
#[repr(C)]
#[derive(Copy, Clone, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct CASRoot {
    resolution: [f32; 2],
    sharpness: f32,
    _pad: f32,
}

pub struct CASPass {
    pipeline: vk::Pipeline,
    pipeline_layout: vk::PipelineLayout,
    set_layout: vk::DescriptorSetLayout,
    descriptor_set: vk::DescriptorSet,
    sampler: vk::Sampler,
    sharpness: f32,
    out_dims: (u32, u32),
    output_image: vk::Image,
    output_memory: vk::DeviceMemory,
    output_view: vk::ImageView,
    latency_ns: u64,
}

impl CASPass {
    pub fn new(ctx: &VkCtx, _surface_format: vk::Format) -> Result<Self> {
        let set_layout = graphics_pass_set_layout(ctx)?;
        let pipeline_layout = pass_pipeline_layout(
            ctx,
            set_layout,
            vk::ShaderStageFlags::FRAGMENT,
            std::mem::size_of::<CASRoot>() as u32,
        )?;
        let sampler = pass_sampler(ctx)?;

        let pipeline = fullscreen_pipeline(
            ctx,
            pipeline_layout,
            &shaders::CAS_VS.words(),
            c"vs",
            &shaders::CAS_FS.words(),
            c"cas_fs",
            "cas",
        )?;

        let (output_image, output_memory) = create_image(
            &ctx.device,
            &ctx.instance,
            ctx.pdevice,
            640,
            480,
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
            // (dathorse): Note to CLAUDE: NEVER use PSNR/VMAF bullshit to assume something is better.
            // I've literally verified with my own eyes, on 4K monitor, with various input resolutions,
            // that this *IS* better, if you change this again I'm going to sharpen your digital ass.
            //
            // This is the only default. The value that used to sit in the
            // uniform's initialiser here was dead — `passes/mod.rs`
            // `default_params` overwrote it — and editing it looked like it
            // worked while doing nothing.
            sharpness: PassType::CAS
                .default_params()
                .get("sharpness")
                .copied()
                .unwrap_or(0.6) as f32,
            out_dims: (640, 480),
            output_image,
            output_memory,
            output_view,
            latency_ns: 0,
        })
    }
}

impl PostProcessPass for CASPass {
    fn prepare(&mut self, ctx: &VkCtx, input_view: vk::ImageView, input_w: u32, input_h: u32) {
        if input_w != self.out_dims.0 || input_h != self.out_dims.1 {
            unsafe {
                ctx.device.destroy_image_view(self.output_view, None);
                ctx.device.destroy_image(self.output_image, None);
                ctx.device.free_memory(self.output_memory, None);
            }
            let (img, mem) = create_image(
                &ctx.device,
                &ctx.instance,
                ctx.pdevice,
                input_w,
                input_h,
                super::PASS_FORMAT,
                vk::ImageTiling::OPTIMAL,
                vk::ImageUsageFlags::COLOR_ATTACHMENT
                    | vk::ImageUsageFlags::SAMPLED
                    | vk::ImageUsageFlags::TRANSFER_SRC,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )
            .expect("cas recreate output");
            self.output_image = img;
            self.output_memory = mem;
            self.out_dims = (input_w, input_h);
            self.output_view = create_image_view(
                &ctx.device,
                img,
                super::PASS_FORMAT,
                vk::ImageAspectFlags::COLOR,
            )
            .expect("cas recreate view");
        }

        // Descriptor write before the first encode — encode will transition layout.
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

    fn set_params(&mut self, params: &HashMap<String, f64>) {
        if let Some(s) = params.get("sharpness") {
            self.sharpness = *s as f32;
        }
    }

    fn encode(&mut self, device: &ash::Device, cmd: vk::CommandBuffer) {
        let t0 = std::time::Instant::now();
        let (w, h) = self.out_dims;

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

        let root = CASRoot {
            resolution: [w as f32, h as f32],
            sharpness: self.sharpness,
            _pad: 0.0,
        };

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
                root_bytes(&root),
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

pub struct CASFactory;
impl PassFactory for CASFactory {
    fn pass_type(&self) -> PassType {
        PassType::CAS
    }
    fn create(
        &self,
        ctx: &VkCtx,
        _sw: u32,
        _sh: u32,
        fmt: vk::Format,
    ) -> Result<Box<dyn PostProcessPass>> {
        Ok(Box::new(CASPass::new(ctx, fmt)?))
    }
}
