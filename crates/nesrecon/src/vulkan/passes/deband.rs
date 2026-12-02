use anyhow::{Context, Result};
use ash::vk;
use std::collections::HashMap;

use super::{
    PassFactory, PassType, PostProcessPass, compute_pass_set_layout, compute_pipeline,
    pass_descriptor_set, pass_pipeline_layout, root_bytes, subresource_color,
};
use crate::vulkan::VkCtx;
use crate::vulkan::{create_image, create_image_view, shaders};

/// Four 8-bit steps. Banding steps are one to a few LSB; real texture in a
/// region this flat is rare, and the tighter inner iteration protects what
/// there is. Raising it smears low-contrast detail before it removes more
/// banding.
pub(crate) const DEFAULT_THRESHOLD: f64 = 4.0 / 255.0;

/// Sixteen pixels, matching what mpv's deband settled on. Wide enough to span
/// the shallow gradients where banding shows, short enough that a flat region
/// that size is usually genuinely flat.
pub(crate) const DEFAULT_RADIUS: f64 = 16.0;

#[repr(C)]
#[derive(Copy, Clone, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct DebandParams {
    resolution: [f32; 2],
    /// How close neighbouring samples must be for a region to count as flat.
    /// In signal units, so 4/255 means "within four 8-bit steps".
    threshold: f32,
    /// How far the outer sample reaches, in pixels. Wider spans wider
    /// gradients and costs nothing extra; it is bounded by how far a genuinely
    /// flat region tends to extend.
    radius: f32,
}

pub struct DebandPass {
    pipeline: vk::Pipeline,
    pipeline_layout: vk::PipelineLayout,
    set_layout: vk::DescriptorSetLayout,
    descriptor_set: vk::DescriptorSet,
    root: DebandParams,
    out_dims: (u32, u32),
    output_image: vk::Image,
    output_memory: vk::DeviceMemory,
    output_view: vk::ImageView,
    noise: crate::vulkan::blue_noise::BlueNoiseTexture,
    latency_ns: u64,
}

impl DebandPass {
    pub fn new(ctx: &VkCtx) -> Result<Self> {
        // The blue-noise table is a second sampled input, at binding 2.
        let set_layout = compute_pass_set_layout(ctx, 1)?;
        let pipeline_layout = pass_pipeline_layout(
            ctx,
            set_layout,
            vk::ShaderStageFlags::COMPUTE,
            std::mem::size_of::<DebandParams>() as u32,
        )?;
        let pipeline = compute_pipeline(
            ctx,
            pipeline_layout,
            &shaders::DEBAND.words(),
            c"deband",
            "deband",
        )?;

        let root = DebandParams {
            resolution: [0.0, 0.0],
            threshold: DEFAULT_THRESHOLD as f32,
            radius: DEFAULT_RADIUS as f32,
        };

        let (output_image, output_memory) = create_image(
            &ctx.device,
            &ctx.instance,
            ctx.pdevice,
            640,
            480,
            super::PASS_FORMAT,
            vk::ImageTiling::OPTIMAL,
            vk::ImageUsageFlags::STORAGE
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

        let noise = crate::vulkan::blue_noise::BlueNoiseTexture::new(ctx)
            .context("deband blue noise tile")?;

        Ok(Self {
            pipeline,
            pipeline_layout,
            set_layout,
            descriptor_set,
            root,
            out_dims: (640, 480),
            output_image,
            output_memory,
            output_view,
            noise,
            latency_ns: 0,
        })
    }
}
impl PostProcessPass for DebandPass {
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
                vk::ImageUsageFlags::STORAGE
                    | vk::ImageUsageFlags::SAMPLED
                    | vk::ImageUsageFlags::TRANSFER_SRC,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )
            .expect("deband recreate output");
            self.output_image = img;
            self.output_memory = mem;
            self.out_dims = (input_w, input_h);
            self.output_view = create_image_view(
                &ctx.device,
                img,
                super::PASS_FORMAT,
                vk::ImageAspectFlags::COLOR,
            )
            .expect("deband recreate view");
        }

        // Update descriptor set
        let input_info = vk::DescriptorImageInfo::default()
            .image_view(input_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let output_info = vk::DescriptorImageInfo::default()
            .image_view(self.output_view)
            .image_layout(vk::ImageLayout::GENERAL);
        let noise_info = vk::DescriptorImageInfo::default()
            .image_view(self.noise.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(self.descriptor_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(std::slice::from_ref(&input_info)),
            vk::WriteDescriptorSet::default()
                .dst_set(self.descriptor_set)
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(std::slice::from_ref(&output_info)),
            vk::WriteDescriptorSet::default()
                .dst_set(self.descriptor_set)
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(std::slice::from_ref(&noise_info)),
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
        let get =
            |key: &str, current: f32| params.get(key).copied().unwrap_or(current as f64) as f32;
        self.root.threshold = get("threshold", self.root.threshold);
        self.root.radius = get("radius", self.root.radius);
    }

    fn encode(&mut self, device: &ash::Device, cmd: vk::CommandBuffer) {
        let t0 = std::time::Instant::now();
        let (w, h) = self.out_dims;

        // Sync output for compute write.  The output may be in SHADER_READ_ONLY_OPTIMAL
        // from the previous frame's encode-post-barrier — use UNDEFINED so the driver
        // handles whatever layout it was actually left in.
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
            .src_access_mask(vk::AccessFlags2::NONE)
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::GENERAL)
            .image(self.output_image)
            .subresource_range(subresource_color());
        unsafe {
            let dep =
                vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&barrier));
            device.cmd_pipeline_barrier2(cmd, &dep);
        }

        unsafe {
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.pipeline);
            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.pipeline_layout,
                0,
                std::slice::from_ref(&self.descriptor_set),
                &[],
            );
            self.root.resolution = [w as f32, h as f32];
            device.cmd_push_constants(
                cmd,
                self.pipeline_layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                root_bytes(&self.root),
            );
            device.cmd_dispatch(cmd, w.div_ceil(8), h.div_ceil(8), 1);
        }

        // Transition output to SHADER_READ_ONLY for next pass / blit
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .src_access_mask(vk::AccessFlags2::SHADER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_READ)
            .old_layout(vk::ImageLayout::GENERAL)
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
        self.noise.destroy(ctx);
        unsafe {
            let _ = ctx
                .device
                .free_descriptor_sets(ctx.descriptor_pool, &[self.descriptor_set]);
            ctx.device.destroy_pipeline(self.pipeline, None);
            ctx.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            ctx.device
                .destroy_descriptor_set_layout(self.set_layout, None);
            ctx.device.destroy_image_view(self.output_view, None);
            ctx.device.destroy_image(self.output_image, None);
            ctx.device.free_memory(self.output_memory, None);
        }
    }
}

pub struct DebandFactory;
impl PassFactory for DebandFactory {
    fn pass_type(&self) -> PassType {
        PassType::Deband
    }
    fn create(
        &self,
        ctx: &VkCtx,
        _sw: u32,
        _sh: u32,
        _fmt: vk::Format,
    ) -> Result<Box<dyn PostProcessPass>> {
        Ok(Box::new(DebandPass::new(ctx)?))
    }
}
