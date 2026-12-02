//! Turns a [`Scene`] into draw calls inside a render pass someone else began.
//!
//! The painter never begins rendering, never presents and never owns a
//! swapchain. It is handed a device, records into a command buffer inside the
//! caller's `vkCmdBeginRendering`, and leaves. That is the whole reason 0069
//! gives for owning the render path: whoever already owns the frame — `nesrecon`
//! with its decoder on the same device, or a headless target in a test — keeps
//! owning it, and the UI draws into it with no second present.
//!
//! What it asks of the device: Vulkan 1.3 dynamic rendering, Vulkan 1.1's
//! `shaderDrawParameters` (every shader reads the draw's first instance), and a colour
//! target in an 8-bit UNORM format. Not sRGB: blending happens in the encoded
//! values, for the reason in `scene.rs`.

use std::ffi::CStr;

use anyhow::{Context, Result, bail};
use ash::vk;
use ash::vk::TaggedStructure;

use crate::atlas::Atlas;
use crate::backdrop::{Blur, Plan, Target};
use crate::scene::{
    Backdrop, Bounds, Fade, GlyphSprite, ImageSprite, Primitive, Quad, Scene, Shadow,
};

/// SPIR-V is a word stream and `include_bytes!` only promises byte alignment.
fn spirv(bytes: &[u8]) -> Vec<u32> {
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

const QUAD_VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/quad.vs_quad.spv"));
const QUAD_FS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/quad.fs_quad.spv"));
const SHADOW_VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/shadow.vs_shadow.spv"));
const SHADOW_FS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/shadow.fs_shadow.spv"));
const GLYPH_VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sprite.vs_glyph.spv"));
const GLYPH_FS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sprite.fs_glyph.spv"));
const IMAGE_VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sprite.vs_image.spv"));
const IMAGE_FS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sprite.fs_image.spv"));

/// gpui's text rendering defaults on Linux: gamma 1.8, grayscale enhanced
/// contrast 1.0. The ratios are gpui's `get_gamma_correction_ratios(1.8)`.
const GAMMA_RATIOS: [f32; 4] = {
    const NORM13: f32 = ((0x10000 as f64) / (255.0 * 255.0) * 4.0) as f32;
    const NORM24: f32 = ((0x100 as f64) / 255.0 * 4.0) as f32;
    [
        0.1469 / 4.0 * NORM13,
        -0.8911 / 4.0 * NORM24,
        1.4644 / 4.0 * NORM13,
        -0.3234 / 4.0 * NORM24,
    ]
};
const GRAYSCALE_CONTRAST: f32 = 1.0;

/// The device the painter lives on. Borrowed, never owned: the painter is a
/// guest in someone else's Vulkan context.
#[derive(Clone, Copy)]
pub struct Gpu<'a> {
    pub instance: &'a ash::Instance,
    pub pdevice: vk::PhysicalDevice,
    pub device: &'a ash::Device,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Globals {
    viewport: [f32; 2],
    scale: f32,
    grayscale_contrast: f32,
    gamma_ratios: [f32; 4],
    mask_width: u32,
    image_width: u32,
    _pad: [u32; 2],
    /// The batch's [`Fade`], in pixels; zero bands for none.
    fade_rect: [f32; 4],
    fade_bands: [f32; 4],
}

/// A host-visible storage buffer that grows and never shrinks.
struct InstanceBuffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: *mut u8,
    capacity: u64,
    set: vk::DescriptorSet,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Quad,
    Shadow,
    Glyph,
    Image,
    Backdrop,
}

/// One instanced draw: which pipeline, which instances, under which clip.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Batch {
    kind: Kind,
    first: u32,
    count: u32,
    clip: Option<Bounds>,
    fade: Option<Fade>,
}

pub struct Painter {
    layout: vk::PipelineLayout,
    set_layout: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    quad_pipeline: vk::Pipeline,
    shadow_pipeline: vk::Pipeline,
    glyph_pipeline: vk::Pipeline,
    image_pipeline: vk::Pipeline,
    quads: InstanceBuffer,
    shadows: InstanceBuffer,
    glyphs: InstanceBuffer,
    images: InstanceBuffer,
    mask_atlas: InstanceBuffer,
    image_atlas: InstanceBuffer,
    /// `(generation, width)` of what is in each atlas buffer now.
    mask_uploaded: (u64, u32),
    image_uploaded: (u64, u32),
    batches: Vec<Batch>,
    blur: Blur,
    backdrops: Vec<Backdrop>,
}

impl Painter {
    /// Build pipelines for colour targets of `format`.
    pub fn new(gpu: Gpu, format: vk::Format) -> Result<Self> {
        let device = gpu.device;

        let binding = vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT);
        let set_layout = unsafe {
            device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default()
                    .bindings(std::slice::from_ref(&binding)),
                None,
            )
        }
        .context("nespaint set layout")?;

        let push = vk::PushConstantRange::default()
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT)
            .size(size_of::<Globals>() as u32);
        let layout = unsafe {
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    // Set 0 is the instances, set 1 the atlas a sprite reads.
                    // Quads and shadows ignore set 1.
                    .set_layouts(&[set_layout, set_layout])
                    .push_constant_ranges(std::slice::from_ref(&push)),
                None,
            )
        }
        .context("nespaint pipeline layout")?;

        // One set per buffer, each rewritten only when its buffer grows.
        let pool_size = vk::DescriptorPoolSize::default()
            .ty(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(6);
        let pool = unsafe {
            device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(6)
                    .pool_sizes(std::slice::from_ref(&pool_size)),
                None,
            )
        }
        .context("nespaint descriptor pool")?;
        let layouts = [set_layout; 6];
        let sets = unsafe {
            device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(pool)
                    .set_layouts(&layouts),
            )
        }
        .context("nespaint descriptor sets")?;

        let quad_pipeline = pipeline(
            device, layout, format, QUAD_VS, QUAD_FS, c"vs_quad", c"fs_quad",
        )?;
        let shadow_pipeline = pipeline(
            device,
            layout,
            format,
            SHADOW_VS,
            SHADOW_FS,
            c"vs_shadow",
            c"fs_shadow",
        )?;
        let glyph_pipeline = pipeline(
            device,
            layout,
            format,
            GLYPH_VS,
            GLYPH_FS,
            c"vs_glyph",
            c"fs_glyph",
        )?;
        let image_pipeline = pipeline(
            device,
            layout,
            format,
            IMAGE_VS,
            IMAGE_FS,
            c"vs_image",
            c"fs_image",
        )?;

        let mut painter = Self {
            layout,
            set_layout,
            pool,
            quad_pipeline,
            shadow_pipeline,
            glyph_pipeline,
            image_pipeline,
            quads: InstanceBuffer::empty(sets[0]),
            shadows: InstanceBuffer::empty(sets[1]),
            glyphs: InstanceBuffer::empty(sets[2]),
            images: InstanceBuffer::empty(sets[3]),
            mask_atlas: InstanceBuffer::empty(sets[4]),
            image_atlas: InstanceBuffer::empty(sets[5]),
            mask_uploaded: (0, 0),
            image_uploaded: (0, 0),
            batches: Vec::new(),
            blur: Blur::new(gpu, format)?,
            backdrops: Vec::new(),
        };
        // Never leave a set pointing at nothing: a zero-instance draw is legal
        // but a set with no buffer bound is not.
        painter.quads.reserve(gpu, 64 * size_of::<Quad>() as u64)?;
        painter
            .shadows
            .reserve(gpu, 16 * size_of::<Shadow>() as u64)?;
        painter
            .glyphs
            .reserve(gpu, 256 * size_of::<GlyphSprite>() as u64)?;
        painter
            .images
            .reserve(gpu, 16 * size_of::<ImageSprite>() as u64)?;
        painter.mask_atlas.reserve(gpu, 4)?;
        painter.image_atlas.reserve(gpu, 4)?;
        Ok(painter)
    }

    /// Copy the scene, and any atlas that changed since last time, into this
    /// painter's buffers. Call before recording, and not while a previous
    /// frame's draws may still be reading them — the buffers are single, not
    /// per-frame-in-flight.
    ///
    /// `masks` is [`crate::Text::atlas`] and `images` is
    /// [`crate::Images::atlas`]; either may be `None` for a scene with no
    /// sprites of that kind.
    pub fn upload(
        &mut self,
        gpu: Gpu,
        scene: &Scene,
        masks: Option<&Atlas>,
        images: Option<&Atlas>,
    ) -> Result<()> {
        let mut quads: Vec<Quad> = Vec::new();
        let mut shadows: Vec<Shadow> = Vec::new();
        let mut glyphs: Vec<GlyphSprite> = Vec::new();
        let mut sprites: Vec<ImageSprite> = Vec::new();
        let mut backdrops: Vec<Backdrop> = Vec::new();
        self.batches.clear();
        let mut clip = None;
        let mut fade = None;
        for p in &scene.primitives {
            let (kind, index) = match *p {
                Primitive::Quad(q) => (Kind::Quad, push(&mut quads, q)),
                Primitive::Shadow(s) => (Kind::Shadow, push(&mut shadows, s)),
                Primitive::Glyph(g) => (Kind::Glyph, push(&mut glyphs, g)),
                Primitive::Image(i) => (Kind::Image, push(&mut sprites, i)),
                Primitive::Clip(c) => {
                    clip = c;
                    continue;
                }
                Primitive::Fade(f) => {
                    fade = f;
                    continue;
                }
                Primitive::Backdrop(b) => (Kind::Backdrop, push(&mut backdrops, b)),
            };
            match self.batches.last_mut() {
                Some(b)
                    if b.kind == kind
                        && b.clip == clip
                        && b.fade == fade
                        && b.first + b.count == index =>
                {
                    b.count += 1
                }
                _ => self.batches.push(Batch {
                    kind,
                    first: index,
                    count: 1,
                    clip,
                    fade,
                }),
            }
        }
        self.backdrops = backdrops;
        self.quads.write(gpu, bytemuck::cast_slice(&quads))?;
        self.shadows.write(gpu, bytemuck::cast_slice(&shadows))?;
        self.glyphs.write(gpu, bytemuck::cast_slice(&glyphs))?;
        self.images.write(gpu, bytemuck::cast_slice(&sprites))?;
        if let Some(a) = masks
            && self.mask_uploaded != (a.generation(), a.width())
        {
            self.mask_atlas.write(gpu, a.bytes())?;
            self.mask_uploaded = (a.generation(), a.width());
        }
        if let Some(a) = images
            && self.image_uploaded != (a.generation(), a.width())
        {
            self.image_atlas.write(gpu, a.bytes())?;
            self.image_uploaded = (a.generation(), a.width());
        }
        Ok(())
    }

    /// Record the uploaded scene into `cmd`, which must be inside a dynamic
    /// rendering pass targeting `extent` in the format this painter was built
    /// for. `scale` is pixels per point.
    ///
    /// # Safety
    /// `cmd` must be recording, inside rendering, on the device this painter
    /// was created on.
    pub unsafe fn record(
        &self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        extent: vk::Extent2D,
        scale: f32,
    ) {
        unsafe { self.draw(device, cmd, extent, scale, &self.batches) }
    }

    /// Render the uploaded scene into `target`, beginning and ending the
    /// rendering itself — which is what lets it stop at a [`Backdrop`], blur
    /// what is already drawn, and carry on. `clear` clears the target first;
    /// `None` draws over what is there.
    ///
    /// The same rule as [`Self::upload`]: not while a previous frame may still
    /// be executing, because the blur's scratch images may be reallocated.
    ///
    /// # Safety
    /// `cmd` must be recording, outside rendering, on this painter's device;
    /// `target` as [`Target`] describes.
    pub unsafe fn render(
        &mut self,
        gpu: Gpu,
        cmd: vk::CommandBuffer,
        target: Target,
        clear: Option<[f32; 4]>,
        scale: f32,
    ) -> Result<()> {
        let device = gpu.device;
        let plans: Vec<Option<Plan>> = self
            .backdrops
            .iter()
            .map(|b| Plan::new(b, scale, target.extent))
            .collect();
        let need = plans
            .iter()
            .flatten()
            .fold(vk::Extent2D::default(), |m, p| vk::Extent2D {
                width: m.width.max(p.down().width),
                height: m.height.max(p.down().height),
            });
        if need.width > 0 {
            self.blur.reserve(gpu, need)?;
        }
        let begin = |load: Option<[f32; 4]>| {
            let attachment = vk::RenderingAttachmentInfo::default()
                .image_view(target.view)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(if load.is_some() {
                    vk::AttachmentLoadOp::CLEAR
                } else {
                    vk::AttachmentLoadOp::LOAD
                })
                .store_op(vk::AttachmentStoreOp::STORE)
                .clear_value(vk::ClearValue {
                    color: vk::ClearColorValue {
                        float32: load.unwrap_or_default(),
                    },
                });
            unsafe {
                device.cmd_begin_rendering(
                    cmd,
                    &vk::RenderingInfo::default()
                        .render_area(vk::Rect2D::default().extent(target.extent))
                        .layer_count(1)
                        .color_attachments(std::slice::from_ref(&attachment)),
                )
            };
        };
        let full = vk::Rect2D::default().extent(target.extent);
        let mut start = 0;
        let mut load = clear;
        unsafe {
            for (i, batch) in self.batches.iter().enumerate() {
                if batch.kind != Kind::Backdrop {
                    continue;
                }
                begin(load.take());
                self.draw(device, cmd, target.extent, scale, &self.batches[start..i]);
                device.cmd_end_rendering(cmd);
                start = i + 1;
                for k in batch.first..batch.first + batch.count {
                    let Some(plan) = &plans[k as usize] else {
                        continue;
                    };
                    let b = &self.backdrops[k as usize];
                    self.blur.blur(device, cmd, &target, plan);
                    begin(None);
                    let sc = batch
                        .clip
                        .map_or(full, |c| scissor(c, scale, target.extent));
                    if sc.extent.width > 0 && sc.extent.height > 0 {
                        device.cmd_set_scissor(cmd, 0, &[sc]);
                        self.blur
                            .composite(device, cmd, target.extent, b, plan, scale);
                    }
                    device.cmd_end_rendering(cmd);
                }
            }
            begin(load.take());
            self.draw(device, cmd, target.extent, scale, &self.batches[start..]);
            device.cmd_end_rendering(cmd);
        }
        Ok(())
    }

    /// Draw `batches` inside rendering. Backdrops are skipped: they need
    /// [`Self::render`], which stops the rendering around them.
    unsafe fn draw(
        &self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        extent: vk::Extent2D,
        scale: f32,
        batches: &[Batch],
    ) {
        let mut globals = Globals {
            viewport: [extent.width as f32, extent.height as f32],
            scale,
            grayscale_contrast: GRAYSCALE_CONTRAST,
            gamma_ratios: GAMMA_RATIOS,
            mask_width: self.mask_uploaded.1,
            image_width: self.image_uploaded.1,
            _pad: [0; 2],
            fade_rect: [0.0; 4],
            fade_bands: [0.0; 4],
        };
        let viewport = vk::Viewport::default()
            .width(extent.width as f32)
            .height(extent.height as f32)
            .max_depth(1.0);
        let full = vk::Rect2D::default().extent(extent);
        unsafe {
            device.cmd_set_viewport(cmd, 0, &[viewport]);
            let push = |g: &Globals| {
                device.cmd_push_constants(
                    cmd,
                    self.layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    bytemuck::bytes_of(g),
                )
            };
            push(&globals);
            let mut fade = None;
            for batch in batches {
                if batch.kind == Kind::Backdrop {
                    continue;
                }
                if batch.fade != fade {
                    fade = batch.fade;
                    let f = fade.unwrap_or_default();
                    let b = f.bounds;
                    globals.fade_rect =
                        [b.origin[0], b.origin[1], b.size[0], b.size[1]].map(|v| v * scale);
                    globals.fade_bands = f.bands.map(|v| v * scale);
                    push(&globals);
                }
                let (pipeline, set, atlas) = match batch.kind {
                    Kind::Quad => (self.quad_pipeline, self.quads.set, None),
                    Kind::Shadow => (self.shadow_pipeline, self.shadows.set, None),
                    Kind::Glyph => (
                        self.glyph_pipeline,
                        self.glyphs.set,
                        Some(self.mask_atlas.set),
                    ),
                    Kind::Image => (
                        self.image_pipeline,
                        self.images.set,
                        Some(self.image_atlas.set),
                    ),
                    Kind::Backdrop => unreachable!(),
                };
                let scissor = batch.clip.map_or(full, |c| scissor(c, scale, extent));
                if scissor.extent.width == 0 || scissor.extent.height == 0 {
                    continue;
                }
                device.cmd_set_scissor(cmd, 0, &[scissor]);
                device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
                device.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.layout,
                    0,
                    &[set],
                    &[],
                );
                if let Some(atlas) = atlas {
                    device.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.layout,
                        1,
                        &[atlas],
                        &[],
                    );
                }
                device.cmd_draw(cmd, 4, batch.count, 0, batch.first);
            }
        }
    }

    /// # Safety
    /// Nothing recorded by this painter may still be executing.
    pub unsafe fn destroy(self, device: &ash::Device) {
        unsafe {
            for b in [
                self.quads,
                self.shadows,
                self.glyphs,
                self.images,
                self.mask_atlas,
                self.image_atlas,
            ] {
                b.destroy(device);
            }
            for p in [
                self.quad_pipeline,
                self.shadow_pipeline,
                self.glyph_pipeline,
                self.image_pipeline,
            ] {
                device.destroy_pipeline(p, None);
            }
            self.blur.destroy(device);
            device.destroy_descriptor_pool(self.pool, None);
            device.destroy_pipeline_layout(self.layout, None);
            device.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

impl InstanceBuffer {
    fn empty(set: vk::DescriptorSet) -> Self {
        Self {
            buffer: vk::Buffer::null(),
            memory: vk::DeviceMemory::null(),
            mapped: std::ptr::null_mut(),
            capacity: 0,
            set,
        }
    }

    fn write(&mut self, gpu: Gpu, bytes: &[u8]) -> Result<()> {
        self.reserve(gpu, bytes.len() as u64)?;
        // SAFETY: `mapped` spans `capacity` bytes of host-coherent memory,
        // which `reserve` just made at least `bytes.len()`.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.mapped, bytes.len()) };
        Ok(())
    }

    fn reserve(&mut self, gpu: Gpu, size: u64) -> Result<()> {
        if size <= self.capacity {
            return Ok(());
        }
        let capacity = size.next_power_of_two().max(1024);
        let device = gpu.device;
        unsafe {
            // Growing only happens in `upload`, which the caller runs with no
            // frame in flight, so the old buffer is free to go.
            if self.buffer != vk::Buffer::null() {
                std::mem::replace(self, Self::empty(self.set)).destroy(device);
            }
            let buffer = device
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(capacity)
                        .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE),
                    None,
                )
                .context("nespaint instance buffer")?;
            let req = device.get_buffer_memory_requirements(buffer);
            let memory_type = find_memory_type(
                gpu,
                req.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )?;
            let memory = device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(memory_type),
                    None,
                )
                .context("nespaint instance memory")?;
            device.bind_buffer_memory(buffer, memory, 0)?;
            let mapped =
                device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())?
                    as *mut u8;

            let info = vk::DescriptorBufferInfo::default()
                .buffer(buffer)
                .range(vk::WHOLE_SIZE);
            let write = vk::WriteDescriptorSet::default()
                .dst_set(self.set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(std::slice::from_ref(&info));
            device.update_descriptor_sets(&[write], &[]);

            self.buffer = buffer;
            self.memory = memory;
            self.mapped = mapped;
            self.capacity = capacity;
        }
        Ok(())
    }

    unsafe fn destroy(self, device: &ash::Device) {
        if self.buffer == vk::Buffer::null() {
            return;
        }
        unsafe {
            device.unmap_memory(self.memory);
            device.destroy_buffer(self.buffer, None);
            device.free_memory(self.memory, None);
        }
    }
}

fn push<T>(v: &mut Vec<T>, t: T) -> u32 {
    v.push(t);
    (v.len() - 1) as u32
}

/// A clip in points to a scissor in pixels, rounded outward and kept on the target.
fn scissor(c: Bounds, scale: f32, extent: vk::Extent2D) -> vk::Rect2D {
    let x0 = (c.origin[0] * scale)
        .floor()
        .clamp(0.0, extent.width as f32);
    let y0 = (c.origin[1] * scale)
        .floor()
        .clamp(0.0, extent.height as f32);
    let x1 = ((c.origin[0] + c.size[0]) * scale)
        .ceil()
        .clamp(0.0, extent.width as f32);
    let y1 = ((c.origin[1] + c.size[1]) * scale)
        .ceil()
        .clamp(0.0, extent.height as f32);
    vk::Rect2D {
        offset: vk::Offset2D {
            x: x0 as i32,
            y: y0 as i32,
        },
        extent: vk::Extent2D {
            width: (x1 - x0) as u32,
            height: (y1 - y0) as u32,
        },
    }
}

pub(crate) fn find_memory_type(
    gpu: Gpu,
    type_bits: u32,
    flags: vk::MemoryPropertyFlags,
) -> Result<u32> {
    let props = unsafe {
        gpu.instance
            .get_physical_device_memory_properties(gpu.pdevice)
    };
    for i in 0..props.memory_type_count {
        if type_bits & (1 << i) != 0
            && props.memory_types[i as usize]
                .property_flags
                .contains(flags)
        {
            return Ok(i);
        }
    }
    bail!("no memory type with {flags:?} in {type_bits:#b}")
}

pub(crate) fn pipeline(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    format: vk::Format,
    vs: &[u8],
    fs: &[u8],
    vs_entry: &CStr,
    fs_entry: &CStr,
) -> Result<vk::Pipeline> {
    let module = |bytes: &[u8]| {
        let words = spirv(bytes);
        unsafe {
            device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)
        }
        .context("nespaint shader module")
    };
    let vs = module(vs)?;
    let fs = module(fs)?;
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vs)
            .name(vs_entry),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fs)
            .name(fs_entry),
    ];
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
    let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
    let viewport_state = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rasterization = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .line_width(1.0);
    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    // Premultiplied "over", for colour and alpha alike: the target's alpha is
    // then the coverage of everything drawn, which is what a transparent
    // window — and the reference's transparent background — needs.
    let blend = vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::ONE)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ONE)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .alpha_blend_op(vk::BlendOp::ADD)
        .color_write_mask(vk::ColorComponentFlags::RGBA);
    let color_blend =
        vk::PipelineColorBlendStateCreateInfo::default().attachments(std::slice::from_ref(&blend));
    let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
    let formats = [format];
    let mut rendering =
        vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);

    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&input_assembly)
        .viewport_state(&viewport_state)
        .rasterization_state(&rasterization)
        .multisample_state(&multisample)
        .color_blend_state(&color_blend)
        .dynamic_state(&dynamic)
        .layout(layout)
        .push(&mut rendering);
    let pipeline =
        unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }
            .map_err(|(_, e)| e)
            .context("nespaint pipeline")?[0];
    unsafe {
        device.destroy_shader_module(vs, None);
        device.destroy_shader_module(fs, None);
    }
    Ok(pipeline)
}
