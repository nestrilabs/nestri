use std::sync::Arc;

use anyhow::Result;
use ash::vk;
use ash::vk::TaggedStructure;

use crate::vulkan::VkCtx;
use crate::vulkan::{
    allocate_command_buffer, begin_command_buffer, create_buffer, create_image, create_image_view,
    create_shader_module, end_command_buffer, shaders, submit_and_wait,
};

// Fallback pointer, drawn when the host has not sent a cursor image yet.
//
// It is a real arrow rather than a quad: the shape is an SDF evaluated over the
// quad's UVs, so it stays crisp at any size and needs no texture. The quad is
// anchored by its top-left corner rather than its centre, so the arrow's tip —
// the part a user aims with — lands exactly on the pointer position.

pub use nesmedia::{CursorImage, CursorState};

pub struct CursorRenderer {
    dot_pipeline: vk::Pipeline,
    dot_pipeline_layout: vk::PipelineLayout,
    dot_set_layout: vk::DescriptorSetLayout,
    tex_pipeline: vk::Pipeline,
    tex_pipeline_layout: vk::PipelineLayout,
    tex_set_layout: vk::DescriptorSetLayout,
    uniform_buffer: vk::Buffer,
    uniform_memory: vk::DeviceMemory,
    dot_descriptor_set: vk::DescriptorSet,
    tex_descriptor_set: vk::DescriptorSet,
    tex_sampler: vk::Sampler,
    cursor_tex: Option<vk::Image>,
    cursor_tex_memory: Option<vk::DeviceMemory>,
    cursor_tex_view: Option<vk::ImageView>,
    cursor_tex_dims: (u32, u32),
    /// The pixels in `cursor_tex`, compared by pointer to skip re-uploading
    /// the same image every frame.
    uploaded: Option<Arc<[u8]>>,
}

impl CursorRenderer {
    pub fn new(ctx: &VkCtx) -> Result<Self> {
        // --- Default dot pipeline ---
        let dot_vert = shaders::CURSOR_DOT_VS.words();
        let dot_frag = shaders::CURSOR_DOT_FS.words();
        let dot_vs = create_shader_module(&ctx.device, &dot_vert)?;
        let dot_fs = create_shader_module(&ctx.device, &dot_frag)?;

        let dot_set_layout = {
            let bindings = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::VERTEX)];
            unsafe {
                ctx.device.create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
            }?
        };

        let dot_pipeline_layout = unsafe {
            ctx.device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(std::slice::from_ref(&dot_set_layout)),
                None,
            )
        }?;

        let dot_pipeline = {
            let vs_entry = std::ffi::CStr::from_bytes_with_nul(b"cursor_vs\0").unwrap();
            let fs_entry = std::ffi::CStr::from_bytes_with_nul(b"cursor_fs\0").unwrap();
            let stages = [
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::VERTEX)
                    .module(dot_vs)
                    .name(vs_entry),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT)
                    .module(dot_fs)
                    .name(fs_entry),
            ];
            create_graphics_pipeline(
                &ctx.device,
                dot_pipeline_layout,
                &stages,
                ctx.swapchain_format,
                true,
                vk::PrimitiveTopology::TRIANGLE_STRIP,
            )?
        };

        unsafe {
            ctx.device.destroy_shader_module(dot_vs, None);
            ctx.device.destroy_shader_module(dot_fs, None);
        }

        // --- Texture pipeline ---
        let tex_vert = shaders::CURSOR_TEX_VS.words();
        let tex_frag = shaders::CURSOR_TEX_FS.words();
        let tex_vs = create_shader_module(&ctx.device, &tex_vert)?;
        let tex_fs = create_shader_module(&ctx.device, &tex_frag)?;

        let tex_set_layout = {
            let bindings = [
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::VERTEX),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(1)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(2)
                    .descriptor_type(vk::DescriptorType::SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            ];
            unsafe {
                ctx.device.create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
            }?
        };

        let tex_pipeline_layout = unsafe {
            ctx.device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(std::slice::from_ref(&tex_set_layout)),
                None,
            )
        }?;

        let tex_pipeline = {
            let vs_entry = std::ffi::CStr::from_bytes_with_nul(b"cursor_tex_vs\0").unwrap();
            let fs_entry = std::ffi::CStr::from_bytes_with_nul(b"cursor_tex_fs\0").unwrap();
            let stages = [
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::VERTEX)
                    .module(tex_vs)
                    .name(vs_entry),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT)
                    .module(tex_fs)
                    .name(fs_entry),
            ];
            create_graphics_pipeline(
                &ctx.device,
                tex_pipeline_layout,
                &stages,
                ctx.swapchain_format,
                true,
                vk::PrimitiveTopology::TRIANGLE_STRIP,
            )?
        };

        unsafe {
            ctx.device.destroy_shader_module(tex_vs, None);
            ctx.device.destroy_shader_module(tex_fs, None);
        }

        // --- Uniform buffer (shared between both pipelines) ---
        let (uniform_buffer, uniform_memory) = create_buffer(
            &ctx.device,
            &ctx.instance,
            ctx.pdevice,
            16,
            vk::BufferUsageFlags::UNIFORM_BUFFER,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;

        // --- Descriptor sets ---
        let dot_descriptor_set = {
            let layouts = [dot_set_layout];
            unsafe {
                ctx.device.allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(ctx.descriptor_pool)
                        .set_layouts(&layouts),
                )
            }?[0]
        };
        let uniform_info = vk::DescriptorBufferInfo::default()
            .buffer(uniform_buffer)
            .offset(0)
            .range(16);
        unsafe {
            ctx.device.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(dot_descriptor_set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                    .buffer_info(std::slice::from_ref(&uniform_info))],
                &[],
            );
        }

        let tex_sampler = unsafe {
            ctx.device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )
        }?;

        let tex_descriptor_set = {
            let layouts = [tex_set_layout];
            unsafe {
                ctx.device.allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(ctx.descriptor_pool)
                        .set_layouts(&layouts),
                )
            }?[0]
        };

        Ok(Self {
            dot_pipeline,
            dot_pipeline_layout,
            dot_set_layout,
            tex_pipeline,
            tex_pipeline_layout,
            tex_set_layout,
            uniform_buffer,
            uniform_memory,
            dot_descriptor_set,
            tex_descriptor_set,
            tex_sampler,
            cursor_tex: None,
            cursor_tex_memory: None,
            cursor_tex_view: None,
            cursor_tex_dims: (0, 0),
            uploaded: None,
        })
    }

    /// Upload `image` if it is not the one already in the texture.
    ///
    /// Called every frame. It used to upload unconditionally, which meant a
    /// staging allocation and a blocking submit-and-wait in front of every
    /// frame for as long as the host had sent a cursor image at all.
    pub fn update_cursor_texture(&mut self, ctx: &VkCtx, image: &CursorImage) {
        if self
            .uploaded
            .as_ref()
            .is_some_and(|u| Arc::ptr_eq(u, &image.rgba))
        {
            return;
        }
        let iw = image.width as u32;
        let ih = image.height as u32;
        // The copy reads `iw * ih` texels from the staging buffer whatever
        // its size, so a short image would have the GPU read past the end of
        // its allocation.
        if iw == 0 || ih == 0 || image.rgba.len() < (iw * ih * 4) as usize {
            tracing::warn!(
                "cursor image {iw}x{ih} with {} bytes of pixels; not drawing it",
                image.rgba.len()
            );
            self.uploaded = Some(image.rgba.clone());
            return;
        }

        // Dispose old texture if dimensions changed
        if self.cursor_tex_dims != (iw, ih) {
            unsafe {
                if let Some(v) = self.cursor_tex_view.take() {
                    ctx.device.destroy_image_view(v, None);
                }
                if let Some(i) = self.cursor_tex.take() {
                    ctx.device.destroy_image(i, None);
                }
                if let Some(m) = self.cursor_tex_memory.take() {
                    ctx.device.free_memory(m, None);
                }
            }
            let (img, mem) = create_image(
                &ctx.device,
                &ctx.instance,
                ctx.pdevice,
                iw,
                ih,
                vk::Format::B8G8R8A8_SRGB,
                vk::ImageTiling::OPTIMAL,
                vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )
            .expect("cursor tex");
            let view = create_image_view(
                &ctx.device,
                img,
                vk::Format::B8G8R8A8_SRGB,
                vk::ImageAspectFlags::COLOR,
            )
            .expect("cursor view");
            self.cursor_tex = Some(img);
            self.cursor_tex_memory = Some(mem);
            self.cursor_tex_view = Some(view);
            self.cursor_tex_dims = (iw, ih);
        }

        let pixels = &image.rgba[..(iw * ih * 4) as usize];
        let (staging, staging_mem) = create_buffer(
            &ctx.device,
            &ctx.instance,
            ctx.pdevice,
            pixels.len() as u64,
            vk::BufferUsageFlags::TRANSFER_SRC,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )
        .expect("cursor staging");
        unsafe {
            let ptr = ctx
                .device
                .map_memory(
                    staging_mem,
                    0,
                    pixels.len() as u64,
                    vk::MemoryMapFlags::empty(),
                )
                .unwrap();
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), ptr as *mut u8, pixels.len());
            ctx.device.unmap_memory(staging_mem);
        }

        let cmd = allocate_command_buffer(&ctx.device, ctx.command_pool).unwrap();
        begin_command_buffer(&ctx.device, cmd).unwrap();

        let tex = self.cursor_tex.unwrap();
        // The previous frame may still be sampling the texture; an execution
        // dependency on everything earlier on this queue keeps the copy from
        // overwriting it mid-read.
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
            .src_access_mask(vk::AccessFlags2::NONE)
            .dst_stage_mask(vk::PipelineStageFlags2::TRANSFER)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .image(tex)
            .subresource_range(subresource_color());
        unsafe {
            ctx.device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default()
                    .image_memory_barriers(std::slice::from_ref(&barrier)),
            );
            ctx.device.cmd_copy_buffer_to_image(
                cmd,
                staging,
                tex,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                std::slice::from_ref(
                    &vk::BufferImageCopy::default()
                        .image_subresource(
                            vk::ImageSubresourceLayers::default()
                                .aspect_mask(vk::ImageAspectFlags::COLOR)
                                .mip_level(0)
                                .base_array_layer(0)
                                .layer_count(1),
                        )
                        .image_extent(vk::Extent3D {
                            width: iw,
                            height: ih,
                            depth: 1,
                        }),
                ),
            );
        }
        let barrier2 = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_READ)
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image(tex)
            .subresource_range(subresource_color());
        unsafe {
            ctx.device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default()
                    .image_memory_barriers(std::slice::from_ref(&barrier2)),
            );
        }

        end_command_buffer(&ctx.device, cmd).unwrap();
        submit_and_wait(&ctx.device, ctx.graphics_queue, &ctx.queue_lock, cmd).unwrap();
        unsafe {
            ctx.device.free_command_buffers(ctx.command_pool, &[cmd]);
            ctx.device.destroy_buffer(staging, None);
            ctx.device.free_memory(staging_mem, None);
        }

        // Update texture descriptor set
        let tex_info = vk::DescriptorImageInfo::default()
            .image_view(self.cursor_tex_view.unwrap())
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let samp_info = vk::DescriptorImageInfo::default().sampler(self.tex_sampler);
        let uniform_info = vk::DescriptorBufferInfo::default()
            .buffer(self.uniform_buffer)
            .offset(0)
            .range(16);
        unsafe {
            ctx.device.update_descriptor_sets(
                &[
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.tex_descriptor_set)
                        .dst_binding(0)
                        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                        .buffer_info(std::slice::from_ref(&uniform_info)),
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.tex_descriptor_set)
                        .dst_binding(1)
                        .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                        .image_info(std::slice::from_ref(&tex_info)),
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.tex_descriptor_set)
                        .dst_binding(2)
                        .descriptor_type(vk::DescriptorType::SAMPLER)
                        .image_info(std::slice::from_ref(&samp_info)),
                ],
                &[],
            );
        }
        self.uploaded = Some(image.rgba.clone());
    }

    pub fn render(
        &self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        cursor: &CursorState,
        frame_width: u32,
        frame_height: u32,
        surf_width: u32,
        surf_height: u32,
        _surface_format: vk::Format,
    ) {
        if !cursor.visible || frame_width == 0 || frame_height == 0 {
            return;
        }

        let ndc_x = (cursor.x / frame_width as f32) * 2.0 - 1.0;
        let ndc_y = 1.0 - (cursor.y / frame_height as f32) * 2.0;

        let has_image = cursor.image.is_some() && self.cursor_tex_view.is_some();

        // Upload uniform
        let mut uniform_data = [0u8; 16];
        if has_image {
            let (iw, ih) = self.cursor_tex_dims;
            let size_x = iw as f32 / frame_width as f32 * 2.0;
            let size_y = ih as f32 / frame_height as f32 * 2.0;
            // The textured quad is centred on what the uniform carries, so the
            // pointer position has to be shifted by where the hotspot sits
            // inside the image. Without this the image is centred on the
            // pointer and the part a user aims with — usually the top-left tip
            // — floats up and left of what will actually be clicked.
            let hotspot = cursor
                .image
                .as_ref()
                .map(|img| hotspot_uv(img.hotspot_x, img.hotspot_y, img.width, img.height))
                .unwrap_or((0.5, 0.5));
            let (cx, cy) = quad_centre_ndc((ndc_x, ndc_y), (size_x, size_y), hotspot);
            uniform_data[0..4].copy_from_slice(&cx.to_le_bytes());
            uniform_data[4..8].copy_from_slice(&cy.to_le_bytes());
            uniform_data[8..12].copy_from_slice(&size_x.to_le_bytes());
            uniform_data[12..16].copy_from_slice(&size_y.to_le_bytes());
        } else {
            // The fallback arrow anchors itself on its tip in the shader, so it
            // wants the pointer position unchanged.
            uniform_data[0..4].copy_from_slice(&ndc_x.to_le_bytes());
            uniform_data[4..8].copy_from_slice(&ndc_y.to_le_bytes());
            // Height as a fraction of the frame, with the width derived from the
            // frame's aspect so the arrow stays square. Using one NDC value for
            // both axes is what made the old fallback a wide box on 16:9.
            let size_y = 0.07f32;
            let size_x = size_y * (frame_height as f32 / frame_width as f32);
            uniform_data[8..12].copy_from_slice(&size_x.to_le_bytes());
            uniform_data[12..16].copy_from_slice(&size_y.to_le_bytes());
        }
        unsafe {
            let ptr = device
                .map_memory(self.uniform_memory, 0, 16, vk::MemoryMapFlags::empty())
                .unwrap();
            std::ptr::copy_nonoverlapping(uniform_data.as_ptr(), ptr as *mut u8, 16);
            device.unmap_memory(self.uniform_memory);
        }

        // Compute letterboxed viewport matching blit pass
        let (vx, vy, vw, vh) = {
            let sw = surf_width as f64;
            let sh = surf_height as f64;
            let fw = frame_width as f64;
            let fh = frame_height as f64;
            if fh == 0.0 || fw == 0.0 {
                (0.0, 0.0, sw, sh)
            } else if fw / fh > sw / sh {
                let h = sw / (fw / fh);
                (0.0, (sh - h) * 0.5, sw, h)
            } else {
                let w = sh * (fw / fh);
                ((sw - w) * 0.5, 0.0, w, sh)
            }
        };

        let viewport = vk::Viewport {
            x: vx as f32,
            y: vy as f32,
            width: vw as f32,
            height: vh as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        let scissor = vk::Rect2D {
            offset: vk::Offset2D {
                x: vx as i32,
                y: vy as i32,
            },
            extent: vk::Extent2D {
                width: vw as u32,
                height: vh as u32,
            },
        };

        unsafe {
            if has_image {
                device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.tex_pipeline);
                device.cmd_set_viewport(cmd, 0, std::slice::from_ref(&viewport));
                device.cmd_set_scissor(cmd, 0, std::slice::from_ref(&scissor));
                device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.tex_pipeline_layout,
                    0,
                    std::slice::from_ref(&self.tex_descriptor_set),
                    &[],
                );
            } else {
                device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.dot_pipeline);
                device.cmd_set_viewport(cmd, 0, std::slice::from_ref(&viewport));
                device.cmd_set_scissor(cmd, 0, std::slice::from_ref(&scissor));
                device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.dot_pipeline_layout,
                    0,
                    std::slice::from_ref(&self.dot_descriptor_set),
                    &[],
                );
            }
            device.cmd_draw(cmd, 4, 1, 0, 0);
        }
    }
}

fn subresource_color() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .base_mip_level(0)
        .level_count(1)
        .base_array_layer(0)
        .layer_count(1)
}

fn create_graphics_pipeline(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    stages: &[vk::PipelineShaderStageCreateInfo],
    color_format: vk::Format,
    blend: bool,
    topology: vk::PrimitiveTopology,
) -> Result<vk::Pipeline> {
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
    let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default().topology(topology);
    let viewport_state = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rasterization = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::CLOCKWISE)
        .line_width(1.0);
    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let color_blend_att = if blend {
        vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA)
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::ONE)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
    } else {
        vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA)
            .blend_enable(false)
    };
    let color_blend = vk::PipelineColorBlendStateCreateInfo::default()
        .attachments(std::slice::from_ref(&color_blend_att));
    let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic_state =
        vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
    let mut rendering_info = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(std::slice::from_ref(&color_format));
    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&input_assembly)
        .viewport_state(&viewport_state)
        .rasterization_state(&rasterization)
        .multisample_state(&multisample)
        .color_blend_state(&color_blend)
        .dynamic_state(&dynamic_state)
        .layout(layout)
        .push(&mut rendering_info);
    let pipes = unsafe {
        device
            .create_graphics_pipelines(vk::PipelineCache::null(), std::slice::from_ref(&info), None)
            .map_err(|(_, e)| e)
    }?;
    Ok(pipes[0])
}

/// Where the hotspot sits inside the cursor image, in UV space (y downward).
///
/// A zero dimension would be a host bug rather than a shape, and dividing by it
/// would put the quad somewhere unrepresentable, so it reads as the centre —
/// the behaviour there was before hotspots were honoured at all.
fn hotspot_uv(hotspot_x: u16, hotspot_y: u16, width: u16, height: u16) -> (f32, f32) {
    if width == 0 || height == 0 {
        return (0.5, 0.5);
    }
    (
        hotspot_x as f32 / width as f32,
        hotspot_y as f32 / height as f32,
    )
}

/// The NDC centre a quad of `size_ndc` needs so that its `hotspot` lands on
/// `pointer_ndc`.
///
/// `cursor_tex.slang` builds the quad as `pos_ndc + corner * size_ndc * 0.5`
/// with `corner` in -1..1, so a UV of (u, v) lands at
/// `centre + ((2u - 1) * size.x, (1 - 2v) * size.y) * 0.5` — NDC y points up
/// while UV y points down, hence the flip on the second term. Solving that for
/// the centre is all this is.
fn quad_centre_ndc(
    pointer_ndc: (f32, f32),
    size_ndc: (f32, f32),
    hotspot: (f32, f32),
) -> (f32, f32) {
    (
        pointer_ndc.0 - (2.0 * hotspot.0 - 1.0) * size_ndc.0 * 0.5,
        pointer_ndc.1 - (1.0 - 2.0 * hotspot.1) * size_ndc.1 * 0.5,
    )
}

#[cfg(test)]
mod tests {
    use super::{hotspot_uv, quad_centre_ndc};

    /// What the shader does with the uniform, so a test can ask where a UV
    /// actually lands rather than restating the arithmetic under test.
    fn uv_to_ndc(centre: (f32, f32), size: (f32, f32), uv: (f32, f32)) -> (f32, f32) {
        (
            centre.0 + (2.0 * uv.0 - 1.0) * size.0 * 0.5,
            centre.1 + (1.0 - 2.0 * uv.1) * size.1 * 0.5,
        )
    }

    fn close(a: (f32, f32), b: (f32, f32)) -> bool {
        (a.0 - b.0).abs() < 1e-5 && (a.1 - b.1).abs() < 1e-5
    }

    #[test]
    fn the_hotspot_lands_on_the_pointer() {
        let pointer = (0.25, -0.5);
        let size = (0.08, 0.14);
        for hotspot in [(0.0, 0.0), (0.5, 0.5), (1.0, 1.0), (0.2, 0.8)] {
            let centre = quad_centre_ndc(pointer, size, hotspot);
            let landed = uv_to_ndc(centre, size, hotspot);
            assert!(
                close(landed, pointer),
                "hotspot {hotspot:?} landed at {landed:?}, wanted {pointer:?}"
            );
        }
    }

    /// The bug this fixes: a top-left hotspot drawn centred puts the tip half a
    /// cursor up and to the left of what the click will hit.
    #[test]
    fn a_top_left_hotspot_is_not_centred() {
        let pointer = (0.0, 0.0);
        let size = (0.08, 0.14);
        let centre = quad_centre_ndc(pointer, size, (0.0, 0.0));
        assert!(
            centre.0 > pointer.0 && centre.1 < pointer.1,
            "quad centre {centre:?} should sit right of and below the pointer"
        );
        assert!(!close(centre, pointer), "centring is what was wrong");
    }

    #[test]
    fn a_centre_hotspot_leaves_the_quad_centred() {
        let pointer = (-0.3, 0.7);
        let size = (0.08, 0.14);
        assert!(close(quad_centre_ndc(pointer, size, (0.5, 0.5)), pointer));
    }

    #[test]
    fn the_hotspot_is_read_in_image_units() {
        assert_eq!(hotspot_uv(0, 0, 32, 32), (0.0, 0.0));
        assert_eq!(hotspot_uv(8, 16, 32, 64), (0.25, 0.25));
        // A degenerate image reads as centred rather than dividing by zero.
        assert_eq!(hotspot_uv(4, 4, 0, 0), (0.5, 0.5));
    }
}
