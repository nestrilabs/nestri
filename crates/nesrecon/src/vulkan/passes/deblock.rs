use anyhow::Result;
use ash::vk;
use std::collections::HashMap;

use super::{
    PassFactory, PassType, PostProcessPass, compute_pass_set_layout, compute_pipeline,
    pass_descriptor_set, pass_pipeline_layout, root_bytes, subresource_color,
};
use crate::vulkan::VkCtx;
use crate::vulkan::{create_image, create_image_view, shaders};

/// Full correction. The filter clamps every pixel's movement to a fraction of
/// `edgeThreshold`, so this scales that clamp rather than a blur radius —
/// there is no radius any more.
pub(crate) const DEFAULT_STRENGTH: f64 = 1.0;

/// H.264's `alpha`: the largest step across a block boundary still treated as
/// an artefact rather than a real edge. Thirteen 8-bit levels, which is roughly
/// what the standard's table gives around QP 28.
///
/// This is not the old parameter of the same name. It used to be the range
/// sigma of a bilateral blur; it is now a decision threshold, and raising it
/// admits stronger edges to be filtered rather than widening a blur.
pub(crate) const DEFAULT_EDGE_THRESHOLD: f64 = 13.0 / 255.0;

/// The block grid a codec's own loop filter works on: `(smallest, largest)`.
///
/// These are not interchangeable. H.265's deblocking filter operates on an 8x8
/// grid and never on 4x4 edges — that was a deliberate parallelism decision in
/// the standard — so filtering at 4 in an HEVC stream touches pixels that cannot
/// carry a boundary. Its largest unit is a 64x64 CTU rather than H.264's 16x16
/// macroblock, and CTU edges are where its worst discontinuities land, so a
/// grid capped at 16 misses them entirely.
///
/// AV1 filters 4x4 edges like H.264 but partitions from a 64 or 128 superblock.
/// 64 is taken as the cap: a 128 boundary is also a 64 boundary, so it still
/// gets the full correction, and assuming 128 would flatten the weighting of
/// everything below it.
///
/// `None` for a codec with no block grid at all. PyroWave is a wavelet codec:
/// its errors are smooth, not edges, so there is nothing for this filter to
/// find and every pixel it touched would only be blurred.
pub(crate) fn block_grid_for(codec: crate::VideoCodec) -> Option<(f64, f64)> {
    match codec {
        crate::VideoCodec::H264 => Some((4.0, 16.0)),
        crate::VideoCodec::H265 => Some((8.0, 64.0)),
        crate::VideoCodec::AV1 => Some((4.0, 64.0)),
        crate::VideoCodec::PyroWave => None,
    }
}

/// H.264's grid, matching the default codec. Replaced by [`block_grid_for`] as
/// soon as the decoder reports what the stream actually is.
pub(crate) const DEFAULT_GRID_MIN: f64 = 4.0;
pub(crate) const DEFAULT_GRID_MAX: f64 = 16.0;

#[repr(C)]
#[derive(Copy, Clone, Default, bytemuck::Pod, bytemuck::Zeroable)]
struct DeblockParams {
    resolution: [f32; 2],
    strength: f32,
    edge_threshold: f32,
    grid_min: f32,
    grid_max: f32,
    _pad: [f32; 2],
}

pub struct DeblockPass {
    pipeline: vk::Pipeline,
    pipeline_layout: vk::PipelineLayout,
    set_layout: vk::DescriptorSetLayout,
    descriptor_set: vk::DescriptorSet,
    root: DeblockParams,
    out_dims: (u32, u32),
    output_image: vk::Image,
    output_memory: vk::DeviceMemory,
    output_view: vk::ImageView,
    latency_ns: u64,
}

impl DeblockPass {
    pub fn new(ctx: &VkCtx) -> Result<Self> {
        let set_layout = compute_pass_set_layout(ctx, 0)?;
        let pipeline_layout = pass_pipeline_layout(
            ctx,
            set_layout,
            vk::ShaderStageFlags::COMPUTE,
            std::mem::size_of::<DeblockParams>() as u32,
        )?;
        let pipeline = compute_pipeline(
            ctx,
            pipeline_layout,
            &shaders::DEBLOCK.words(),
            c"deblock",
            "deblock",
        )?;

        let root = DeblockParams {
            resolution: [0.0, 0.0],
            strength: DEFAULT_STRENGTH as f32,
            edge_threshold: DEFAULT_EDGE_THRESHOLD as f32,
            grid_min: DEFAULT_GRID_MIN as f32,
            grid_max: DEFAULT_GRID_MAX as f32,
            _pad: [0.0; 2],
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
            latency_ns: 0,
        })
    }
}
impl PostProcessPass for DeblockPass {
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
            .expect("deblock recreate output");
            self.output_image = img;
            self.output_memory = mem;
            self.out_dims = (input_w, input_h);
            self.output_view = create_image_view(
                &ctx.device,
                img,
                super::PASS_FORMAT,
                vk::ImageAspectFlags::COLOR,
            )
            .expect("deblock recreate view");
        }

        // Update descriptor set
        let input_info = vk::DescriptorImageInfo::default()
            .image_view(input_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let output_info = vk::DescriptorImageInfo::default()
            .image_view(self.output_view)
            .image_layout(vk::ImageLayout::GENERAL);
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
        self.root.strength = get("strength", self.root.strength);
        self.root.edge_threshold = get("edgeThreshold", self.root.edge_threshold);
        self.root.grid_min = get("gridMin", self.root.grid_min);
        self.root.grid_max = get("gridMax", self.root.grid_max);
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

pub struct DeblockFactory;
impl PassFactory for DeblockFactory {
    fn pass_type(&self) -> PassType {
        PassType::Deblock
    }
    fn create(
        &self,
        ctx: &VkCtx,
        _sw: u32,
        _sh: u32,
        _fmt: vk::Format,
    ) -> Result<Box<dyn PostProcessPass>> {
        Ok(Box::new(DeblockPass::new(ctx)?))
    }
}
