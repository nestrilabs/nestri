//! A Vulkan context with no window, for rendering a scene straight to memory.
//!
//! This is what the fixture tests run on, and why they need no display, no
//! compositor and nobody watching: a scene goes in, RGBA bytes come out, and
//! the bytes are compared with a reference. It is deliberately slow and
//! obvious — one submit, one fence, wait — and nothing a live surface should
//! use.

use anyhow::{Context, Result, anyhow};
use ash::vk;
use ash::vk::TaggedStructure;

use crate::atlas::Atlas;
use crate::painter::{Gpu, Painter, find_memory_type};
use crate::scene::Scene;

/// The target format. UNORM, not sRGB: see `painter.rs`.
pub const FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

/// One rendered frame. `rgba` is `width * height * 4` bytes, row-major,
/// **premultiplied** — which is what the blend writes, and what a comparison
/// against a transparent reference has to use, since the colour of a pixel
/// with no alpha is not a number anyone produced.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct Headless {
    _entry: ash::Entry,
    instance: ash::Instance,
    pdevice: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    pool: vk::CommandPool,
    /// What `vkGetPhysicalDeviceProperties` calls the device, so a result can
    /// say which GPU produced it.
    pub device_name: String,
}

impl Headless {
    /// The first device with a graphics queue, or the one whose name contains
    /// `$NESPAINT_DEVICE` when that is set.
    pub fn new() -> Result<Self> {
        // The loader is opened at run time rather than linked, so a missing one
        // is an error here instead of a binary that will not start.
        let entry = unsafe { ash::Entry::load() }
            .context("loading the Vulkan loader — is one installed?")?;
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let instance = unsafe {
            entry.create_instance(
                &vk::InstanceCreateInfo::default().application_info(&app),
                None,
            )
        }
        .context("vkCreateInstance — is a Vulkan driver installed?")?;

        let wanted = std::env::var("NESPAINT_DEVICE").ok();
        let mut chosen = None;
        for pdevice in unsafe { instance.enumerate_physical_devices()? } {
            let props = unsafe { instance.get_physical_device_properties(pdevice) };
            let name = props
                .device_name_as_c_str()
                .map(|c| c.to_string_lossy().into_owned())
                .unwrap_or_default();
            if props.api_version < vk::API_VERSION_1_3 {
                continue;
            }
            if let Some(w) = &wanted
                && !name.contains(w.as_str())
            {
                continue;
            }
            let families = unsafe { instance.get_physical_device_queue_family_properties(pdevice) };
            if let Some(family) = families
                .iter()
                .position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            {
                chosen = Some((pdevice, family as u32, name));
                break;
            }
        }
        let (pdevice, family, device_name) = chosen.ok_or_else(|| match &wanted {
            Some(w) => {
                anyhow!("no Vulkan 1.3 device with a graphics queue matches NESPAINT_DEVICE={w:?}")
            }
            None => anyhow!("no Vulkan 1.3 device with a graphics queue"),
        })?;

        let priorities = [1.0];
        let queue_info = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&priorities);
        let mut features13 = vk::PhysicalDeviceVulkan13Features::default().dynamic_rendering(true);
        // nespaint's shaders read the draw's first instance, which is SPIR-V's
        // DrawParameters: core in 1.1, but only once this feature is on.
        let mut features11 =
            vk::PhysicalDeviceVulkan11Features::default().shader_draw_parameters(true);
        let device = unsafe {
            instance.create_device(
                pdevice,
                &vk::DeviceCreateInfo::default()
                    .queue_create_infos(std::slice::from_ref(&queue_info))
                    .push(&mut features13)
                    .push(&mut features11),
                None,
            )
        }
        .context("vkCreateDevice")?;
        let queue = unsafe { device.get_device_queue(family, 0) };
        let pool = unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(family),
                None,
            )
        }?;

        Ok(Self {
            _entry: entry,
            instance,
            pdevice,
            device,
            queue,
            pool,
            device_name,
        })
    }

    pub fn gpu(&self) -> Gpu<'_> {
        Gpu {
            instance: &self.instance,
            pdevice: self.pdevice,
            device: &self.device,
        }
    }

    /// Render `scene` at `scale` pixels per point into a `width`×`height`
    /// pixel target cleared to transparent, and read it back. `atlases` is
    /// `(masks, images)`, as [`Painter::upload`] takes them.
    pub fn render(
        &self,
        painter: &mut Painter,
        scene: &Scene,
        atlases: (Option<&Atlas>, Option<&Atlas>),
        width: u32,
        height: u32,
        scale: f32,
    ) -> Result<Frame> {
        let gpu = self.gpu();
        let device = &self.device;
        painter.upload(gpu, scene, atlases.0, atlases.1)?;
        let extent = vk::Extent2D { width, height };

        unsafe {
            let image = device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(FORMAT)
                    .extent(vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(
                        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
                    ),
                None,
            )?;
            let req = device.get_image_memory_requirements(image);
            let image_memory = device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(find_memory_type(
                        gpu,
                        req.memory_type_bits,
                        vk::MemoryPropertyFlags::DEVICE_LOCAL,
                    )?),
                None,
            )?;
            device.bind_image_memory(image, image_memory, 0)?;
            let range = vk::ImageSubresourceRange::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .level_count(1)
                .layer_count(1);
            let view = device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(FORMAT)
                    .subresource_range(range),
                None,
            )?;

            let size = (width * height * 4) as u64;
            let readback = device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST),
                None,
            )?;
            let breq = device.get_buffer_memory_requirements(readback);
            let readback_memory = device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(breq.size)
                    .memory_type_index(find_memory_type(
                        gpu,
                        breq.memory_type_bits,
                        vk::MemoryPropertyFlags::HOST_VISIBLE
                            | vk::MemoryPropertyFlags::HOST_COHERENT,
                    )?),
                None,
            )?;
            device.bind_buffer_memory(readback, readback_memory, 0)?;

            let cmd = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.pool)
                    .command_buffer_count(1),
            )?[0];
            device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;

            let to_attachment = vk::ImageMemoryBarrier::default()
                .image(image)
                .subresource_range(range)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_attachment],
            );

            // Through `render`, not `record`, so backdrops are drawn too.
            painter.render(
                gpu,
                cmd,
                crate::Target {
                    image,
                    view,
                    extent,
                },
                Some([0.0; 4]),
                scale,
            )?;

            let to_transfer = vk::ImageMemoryBarrier::default()
                .image(image)
                .subresource_range(range)
                .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ);
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[to_transfer],
            );
            let region = vk::BufferImageCopy::default()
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
            device.cmd_copy_image_to_buffer(
                cmd,
                image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                readback,
                &[region],
            );
            let to_host = vk::BufferMemoryBarrier::default()
                .buffer(readback)
                .size(vk::WHOLE_SIZE)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ);
            device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[],
                &[to_host],
                &[],
            );
            device.end_command_buffer(cmd)?;

            let fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            device.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().command_buffers(&[cmd])],
                fence,
            )?;
            device.wait_for_fences(&[fence], true, u64::MAX)?;

            let mapped = device.map_memory(readback_memory, 0, size, vk::MemoryMapFlags::empty())?
                as *const u8;
            let rgba = std::slice::from_raw_parts(mapped, size as usize).to_vec();
            device.unmap_memory(readback_memory);

            device.destroy_fence(fence, None);
            device.free_command_buffers(self.pool, &[cmd]);
            device.destroy_buffer(readback, None);
            device.free_memory(readback_memory, None);
            device.destroy_image_view(view, None);
            device.destroy_image(image, None);
            device.free_memory(image_memory, None);

            Ok(Frame {
                width,
                height,
                rgba,
            })
        }
    }
}

impl Drop for Headless {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}
