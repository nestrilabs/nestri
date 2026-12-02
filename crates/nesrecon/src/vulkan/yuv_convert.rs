use anyhow::{Context, Result};
use ash::vk;

use super::{VkCtx, create_buffer, create_shader_module, shaders};

/// Which matrix takes the stream's YUV samples to RGB, and how its samples
/// were quantised. Defined in `nesmedia`, beside the bitstream parsing that
/// reads them out of a stream.
pub use nesmedia::{ColourRange, ColourSpace};

/// The `params.matrix` value the shader branches on.
fn matrix_id(space: ColourSpace) -> u32 {
    match space {
        ColourSpace::Sdr709 => 0,
        ColourSpace::Hdr2100Pq => 1,
    }
}

/// How the decoder's samples sit in memory, which is not the same thing as
/// how many bits they carry.
///
/// P010 is the case that forces the distinction: ten-bit samples in sixteen-bit
/// words, shifted up so the ten bits are the most significant. A `R16_UNORM`
/// view normalises against 65535, so a ten-bit white of 1023 arrives as
/// `1023 << 6` over 65535 rather than as 1.0, and every level below it is off
/// by the same factor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleLayout {
    /// Bits of actual signal per sample.
    pub bit_depth: u8,
    /// Bits of storage per sample, which the view normalises against.
    pub container_bits: u8,
}

impl Default for SampleLayout {
    fn default() -> Self {
        Self {
            bit_depth: 8,
            container_bits: 8,
        }
    }
}

impl SampleLayout {
    /// The layout of a decoded picture in `format`.
    pub fn of(format: crate::decode::video::VideoFormat) -> Self {
        match format {
            crate::decode::video::VideoFormat::NV12 => Self {
                bit_depth: 8,
                container_bits: 8,
            },
            crate::decode::video::VideoFormat::P010 => Self {
                bit_depth: 10,
                container_bits: 16,
            },
        }
    }

    /// What a stored sample of value `level` normalises to, given that the view
    /// divides by the largest value the container can hold.
    fn normalised(self, level: f32) -> f32 {
        let shift = self.container_bits.saturating_sub(self.bit_depth);
        let storable = ((1u32 << self.container_bits) - 1) as f32;
        (level * (1u32 << shift) as f32) / storable
    }

    /// The largest signal level, as a stored value: 255 at eight bits, 1023 at
    /// ten, before any container shift.
    fn peak(self) -> f32 {
        ((1u32 << self.bit_depth) - 1) as f32
    }

    /// Studio levels scale with the depth: 16..235 at eight bits is 64..940 at
    /// ten, which is the same `16 << (n - 8)`.
    fn studio(self, level: f32) -> f32 {
        level * (1u32 << self.bit_depth.saturating_sub(8)) as f32
    }
}

/// The `params.range` the shader applies: luma offset, luma scale, chroma
/// centre, chroma scale, in the normalised units the views actually produce.
///
/// Derived here rather than in the shader because it depends on the sample
/// layout, which the shader cannot see. Both halves of that matter: the
/// limited-range chroma centre moves with the bit depth, and every level moves
/// again when the samples sit in a wider container than they fill.
fn range_coefficients(range: ColourRange, layout: SampleLayout) -> [f32; 4] {
    let at = |level: f32| layout.normalised(level);
    match range {
        ColourRange::Full => {
            let white = at(layout.peak());
            let neutral = at((1u32 << (layout.bit_depth - 1)) as f32);
            // 1.0 and 0.5 exactly whenever the samples fill their container,
            // which is every case but P010.
            [0.0, 1.0 / white, neutral, 1.0 / white]
        }
        ColourRange::Limited => {
            let low = at(layout.studio(16.0));
            let luma_span = at(layout.studio(235.0)) - low;
            let neutral = at((1u32 << (layout.bit_depth - 1)) as f32);
            let chroma_span = at(layout.studio(240.0)) - low;
            [low, 1.0 / luma_span, neutral, 1.0 / chroma_span]
        }
    }
}

/// Inputs for one YUV→RGBA conversion. The views are always two single-
/// component textures (luma R8, chroma R8G8); `rgba` is the storage-image output.
pub struct ConvertInputs<'a> {
    /// The image(s) the two views read from, to be made shader-readable.
    ///
    /// One multi-planar picture behind both views on the Vulkan decode path,
    /// where the views are per-plane views of the decoder's own image; a separate
    /// image per plane on the DMA-BUF path.
    pub src_images: &'a [vk::Image],
    pub y_view: vk::ImageView,
    pub uv_view: vk::ImageView,
    pub rgba_image: vk::Image,
    pub rgba_view: vk::ImageView,
    pub width: u32,
    pub height: u32,
    /// Current layout of `src_images`.
    ///
    /// `GENERAL` means the sources are already readable and must be left exactly
    /// as they are — that is what the decoder's zero-copy path hands over, and
    /// transitioning a picture the decoder may still be using as a reference is
    /// not ours to do. Anything else is transitioned to
    /// `SHADER_READ_ONLY_OPTIMAL`, whether that means preserving a private copy's
    /// contents or discarding from `UNDEFINED` for a freshly imported DMA-BUF.
    pub src_layout: vk::ImageLayout,
}

/// Inputs for one three-plane conversion: PyroWave's Y, Cb and Cr, each a
/// single-component image in `GENERAL`, already readable once the frame's
/// timeline point is reached (which the caller's submission waits on).
pub struct PlanarInputs {
    pub y_view: vk::ImageView,
    pub cb_view: vk::ImageView,
    pub cr_view: vk::ImageView,
    /// 0 for 4:4:4, 1 for 4:2:0.
    pub chroma_shift: u32,
    pub rgba_image: vk::Image,
    pub rgba_view: vk::ImageView,
    pub width: u32,
    pub height: u32,
}

/// Size of the `Params` uniform: four `u32`s followed by the four floats of
/// `range_coefficients`, which is already a multiple of the 16 bytes a uniform
/// struct is rounded up to.
const UNIFORM_SIZE: vk::DeviceSize = 32;
/// One `uint`: the running peak the shader maintains with an atomic maximum.
const PEAK_SIZE: vk::DeviceSize = 4;

pub struct YuvConverter {
    pipeline: vk::Pipeline,
    pipeline_layout: vk::PipelineLayout,
    descriptor_set_layout: vk::DescriptorSetLayout,
    descriptor_set: vk::DescriptorSet,
    uniform_buffer: vk::Buffer,
    uniform_memory: vk::DeviceMemory,
    /// The brightest colour component the shader has written, as the signal
    /// value times 65535. See [`YuvConverter::peak_signal`].
    peak_buffer: vk::Buffer,
    peak_memory: vk::DeviceMemory,
    peak_mapped: *mut u32,
    /// The three-plane converter: its own pipeline and set, the same uniform
    /// and peak buffers. Only one conversion is recorded per frame.
    planar_pipeline: vk::Pipeline,
    planar_pipeline_layout: vk::PipelineLayout,
    planar_descriptor_set: vk::DescriptorSet,
    colour_space: ColourSpace,
    range: ColourRange,
    /// Whether `range` came from the stream or is just the default.
    ///
    /// Nothing reads `video_full_range_flag` yet, so today this is always
    /// false and the range shown to a person says so. It is here rather than
    /// inferred later because "we assumed full range" and "the stream said
    /// full range" look identical in a picture and are not the same claim.
    range_from_stream: bool,
    layout: SampleLayout,
}
impl YuvConverter {
    /// The brightest colour component written since the stream began, as a
    /// signal value in `0..=1`, or `None` before anything has been converted.
    ///
    /// For a PQ stream this is the maximum content light level -- the
    /// brightest pixel the content contains -- once put through the PQ curve.
    /// Measured rather than declared, because what a host says its session can
    /// do and what a game actually renders are different numbers: a session
    /// advertised at 400 nits was measured carrying 706, and a compositor told
    /// the smaller figure has to either clip the highlights or map as though
    /// they do not exist.
    ///
    /// A running maximum over the whole stream, which is what the measure
    /// means, and monotonic, which is why reading it needs no synchronisation
    /// with the GPU: a read that races a write returns the previous value and
    /// the next frame corrects it.
    pub fn peak_signal(&self) -> Option<f32> {
        let raw = unsafe { self.peak_mapped.read_volatile() };
        (raw > 0).then(|| raw as f32 / 65535.0)
    }

    /// Set how the stream's YUV samples are read. Takes effect on the next
    /// dispatch, since the value is written into the uniform each time.
    pub fn set_colour_space(&mut self, colour_space: ColourSpace) {
        if self.colour_space == colour_space {
            return;
        }
        self.colour_space = colour_space;
        // The peak describes a stream, and this is a different one. Carrying
        // it across is wrong in both directions: a brighter stream leaves its
        // peak behind to overstate a dimmer one, and -- the case that made
        // this necessary -- an SDR stretch fills the buffer with signal values
        // that reach 1.0, which read back through the PQ curve as the full
        // ten thousand nits. Declaring that is precisely the assumption all of
        // this exists to stop a compositor making.
        self.reset_peak();
    }

    /// Forget the brightest pixel seen so far.
    fn reset_peak(&mut self) {
        unsafe { self.peak_mapped.write_volatile(0) };
    }

    /// Set the range the stream quantised to, as the bitstream declared it.
    pub fn set_range(&mut self, range: ColourRange) {
        self.range = range;
        self.range_from_stream = true;
    }

    /// What is being applied: matrix, range, whether the range was read or
    /// assumed, and how the samples sit in memory.
    pub fn applied(&self) -> (ColourSpace, ColourRange, bool, SampleLayout) {
        (
            self.colour_space,
            self.range,
            self.range_from_stream,
            self.layout,
        )
    }

    /// Set how the samples the views read sit in memory. Cheap, and set from
    /// the frame on every import rather than plumbed through the app, so it
    /// cannot drift from what was actually decoded.
    pub fn set_sample_layout(&mut self, layout: SampleLayout) {
        self.layout = layout;
    }

    pub fn new(ctx: &VkCtx) -> Result<Self> {
        let device = &ctx.device;

        let spirv = shaders::YUV_TO_RGBA.words();
        let cs_module = create_shader_module(device, &spirv)?;

        let bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            vk::DescriptorSetLayoutBinding::default()
                .binding(2)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            vk::DescriptorSetLayoutBinding::default()
                .binding(3)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            vk::DescriptorSetLayoutBinding::default()
                .binding(4)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
        ];

        let set_layout = unsafe {
            device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )
        }
        .context("yuv converter descriptor set layout")?;

        let pipeline_layout = unsafe {
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(std::slice::from_ref(&set_layout)),
                None,
            )
        }
        .context("yuv converter pipeline layout")?;

        let cs_entry = unsafe { std::ffi::CStr::from_bytes_with_nul_unchecked(b"yuv_to_rgba\0") };
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(cs_module)
            .name(cs_entry);

        let create_info = vk::ComputePipelineCreateInfo::default()
            .stage(stage)
            .layout(pipeline_layout);

        let pipeline = unsafe {
            device
                .create_compute_pipelines(
                    vk::PipelineCache::null(),
                    std::slice::from_ref(&create_info),
                    None,
                )
                .map_err(|(_, e)| e)
        }
        .context("yuv converter compute pipeline")?[0];

        unsafe {
            device.destroy_shader_module(cs_module, None);
        }

        let layouts = [set_layout];
        let sets = unsafe {
            device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(ctx.descriptor_pool)
                    .set_layouts(&layouts),
            )
        }
        .context("yuv converter allocate descriptor set")?;
        let descriptor_set = sets[0];

        let (uniform_buffer, uniform_memory) = create_buffer(
            device,
            &ctx.instance,
            ctx.pdevice,
            UNIFORM_SIZE,
            vk::BufferUsageFlags::UNIFORM_BUFFER,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;

        // Host-visible so reading it is a load rather than a copy and a wait.
        // Four bytes, written by every invocation of the shader through an
        // atomic maximum and read from here whenever anyone asks.
        let (peak_buffer, peak_memory) = create_buffer(
            device,
            &ctx.instance,
            ctx.pdevice,
            PEAK_SIZE,
            vk::BufferUsageFlags::STORAGE_BUFFER,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;
        let peak_mapped =
            unsafe { device.map_memory(peak_memory, 0, PEAK_SIZE, vk::MemoryMapFlags::empty()) }
                .context("map the peak buffer")? as *mut u32;
        // Persistently mapped, and zeroed before the shader can reach it.
        unsafe { peak_mapped.write_volatile(0) };

        let buf_info = vk::DescriptorBufferInfo::default()
            .buffer(uniform_buffer)
            .offset(0)
            .range(UNIFORM_SIZE);
        let peak_info = vk::DescriptorBufferInfo::default()
            .buffer(peak_buffer)
            .offset(0)
            .range(PEAK_SIZE);
        unsafe {
            device.update_descriptor_sets(
                &[
                    vk::WriteDescriptorSet::default()
                        .dst_set(descriptor_set)
                        .dst_binding(3)
                        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                        .buffer_info(std::slice::from_ref(&buf_info)),
                    vk::WriteDescriptorSet::default()
                        .dst_set(descriptor_set)
                        .dst_binding(4)
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .buffer_info(std::slice::from_ref(&peak_info)),
                ],
                &[],
            );
        }

        let (planar_pipeline, planar_pipeline_layout, planar_descriptor_set) =
            Self::planar_pipeline(ctx, uniform_buffer, peak_buffer)?;

        Ok(Self {
            pipeline,
            pipeline_layout,
            descriptor_set_layout: set_layout,
            descriptor_set,
            planar_pipeline,
            planar_pipeline_layout,
            planar_descriptor_set,
            uniform_buffer,
            uniform_memory,
            peak_buffer,
            peak_memory,
            peak_mapped,
            colour_space: ColourSpace::default(),
            range: ColourRange::default(),
            range_from_stream: false,
            layout: SampleLayout::default(),
        })
    }

    /// The three-plane pipeline, with its set's buffers already bound.
    fn planar_pipeline(
        ctx: &VkCtx,
        uniform_buffer: vk::Buffer,
        peak_buffer: vk::Buffer,
    ) -> Result<(vk::Pipeline, vk::PipelineLayout, vk::DescriptorSet)> {
        let device = &ctx.device;
        let binding = |i: u32, ty: vk::DescriptorType| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(i)
                .descriptor_type(ty)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        };
        let bindings = [
            binding(0, vk::DescriptorType::SAMPLED_IMAGE),
            binding(1, vk::DescriptorType::SAMPLED_IMAGE),
            binding(2, vk::DescriptorType::SAMPLED_IMAGE),
            binding(3, vk::DescriptorType::STORAGE_IMAGE),
            binding(4, vk::DescriptorType::UNIFORM_BUFFER),
            binding(5, vk::DescriptorType::STORAGE_BUFFER),
        ];
        let set_layout = unsafe {
            device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )
        }
        .context("planar converter descriptor set layout")?;
        let pipeline_layout = unsafe {
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(std::slice::from_ref(&set_layout)),
                None,
            )
        }
        .context("planar converter pipeline layout")?;

        let module = create_shader_module(device, &shaders::YUV_PLANAR_TO_RGBA.words())?;
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(module)
            .name(c"yuv_planar_to_rgba");
        let created = unsafe {
            device.create_compute_pipelines(
                vk::PipelineCache::null(),
                &[vk::ComputePipelineCreateInfo::default()
                    .stage(stage)
                    .layout(pipeline_layout)],
                None,
            )
        };
        unsafe { device.destroy_shader_module(module, None) };
        let pipeline = created
            .map_err(|(_, e)| e)
            .context("planar converter compute pipeline")?[0];

        let set = unsafe {
            device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(ctx.descriptor_pool)
                    .set_layouts(std::slice::from_ref(&set_layout)),
            )
        }
        .context("planar converter descriptor set")?[0];
        let uniform = vk::DescriptorBufferInfo::default()
            .buffer(uniform_buffer)
            .range(UNIFORM_SIZE);
        let peak = vk::DescriptorBufferInfo::default()
            .buffer(peak_buffer)
            .range(PEAK_SIZE);
        unsafe {
            device.update_descriptor_sets(
                &[
                    vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(4)
                        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                        .buffer_info(std::slice::from_ref(&uniform)),
                    vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(5)
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .buffer_info(std::slice::from_ref(&peak)),
                ],
                &[],
            );
        }
        Ok((pipeline, pipeline_layout, set))
    }

    /// Convert three planes into `rgba`. The planes are read in `GENERAL`
    /// where they lie: they are nespyro's, and its frame's timeline point,
    /// which the submission waits on, is what makes them readable.
    pub fn dispatch_planar(
        &mut self,
        ctx: &VkCtx,
        cmd: vk::CommandBuffer,
        inputs: PlanarInputs,
    ) -> Result<()> {
        let device = &ctx.device;
        self.begin_output(device, cmd, inputs.rgba_image);

        let plane = |view| {
            vk::DescriptorImageInfo::default()
                .image_view(view)
                .image_layout(vk::ImageLayout::GENERAL)
        };
        let infos = [
            plane(inputs.y_view),
            plane(inputs.cb_view),
            plane(inputs.cr_view),
        ];
        let rgba_info = vk::DescriptorImageInfo::default()
            .image_view(inputs.rgba_view)
            .image_layout(vk::ImageLayout::GENERAL);
        let mut writes: Vec<_> = infos
            .iter()
            .enumerate()
            .map(|(i, info)| {
                vk::WriteDescriptorSet::default()
                    .dst_set(self.planar_descriptor_set)
                    .dst_binding(i as u32)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(std::slice::from_ref(info))
            })
            .collect();
        writes.push(
            vk::WriteDescriptorSet::default()
                .dst_set(self.planar_descriptor_set)
                .dst_binding(3)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(std::slice::from_ref(&rgba_info)),
        );
        unsafe { device.update_descriptor_sets(&writes, &[]) };

        self.write_uniforms(device, inputs.width, inputs.height, inputs.chroma_shift)?;
        unsafe {
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.planar_pipeline);
            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                self.planar_pipeline_layout,
                0,
                std::slice::from_ref(&self.planar_descriptor_set),
                &[],
            );
            device.cmd_dispatch(cmd, inputs.width.div_ceil(8), inputs.height.div_ceil(8), 1);
        }
        self.end_output(device, cmd, inputs.rgba_image);
        Ok(())
    }

    /// Make the output writable by the conversion.
    fn begin_output(&self, device: &ash::Device, cmd: vk::CommandBuffer, rgba_image: vk::Image) {
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
            .src_access_mask(vk::AccessFlags2::NONE)
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::GENERAL)
            .image(rgba_image)
            .subresource_range(subresource_color());
        let dep =
            vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&barrier));
        unsafe { device.cmd_pipeline_barrier2(cmd, &dep) };
    }

    /// Hand the output to the fragment stage that samples it.
    fn end_output(&self, device: &ash::Device, cmd: vk::CommandBuffer, rgba_image: vk::Image) {
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .src_access_mask(vk::AccessFlags2::SHADER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_READ)
            .old_layout(vk::ImageLayout::GENERAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image(rgba_image)
            .subresource_range(subresource_color());
        let dep =
            vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&barrier));
        unsafe { device.cmd_pipeline_barrier2(cmd, &dep) };
    }

    /// The uniform both converters read. Word 3 is the chroma shift for the
    /// planar one and unused by the other, which reads it as padding.
    fn write_uniforms(
        &self,
        device: &ash::Device,
        width: u32,
        height: u32,
        word3: u32,
    ) -> Result<()> {
        let coeffs = range_coefficients(self.range, self.layout);
        let uniforms: [u32; 8] = [
            width,
            height,
            matrix_id(self.colour_space),
            word3,
            coeffs[0].to_bits(),
            coeffs[1].to_bits(),
            coeffs[2].to_bits(),
            coeffs[3].to_bits(),
        ];
        unsafe {
            let ptr = device.map_memory(
                self.uniform_memory,
                0,
                UNIFORM_SIZE,
                vk::MemoryMapFlags::empty(),
            )?;
            std::ptr::copy_nonoverlapping(uniforms.as_ptr(), ptr as *mut u32, uniforms.len());
            device.unmap_memory(self.uniform_memory);
        }
        Ok(())
    }

    /// Convert from explicit plane views into `rgba`. See
    /// [`ConvertInputs::src_layout`] for how the sources are made readable.
    pub fn dispatch_views(
        &mut self,
        ctx: &VkCtx,
        cmd: vk::CommandBuffer,
        inputs: ConvertInputs<'_>,
    ) -> Result<()> {
        let device = &ctx.device;
        let ConvertInputs {
            src_images,
            y_view,
            uv_view,
            rgba_image,
            rgba_view,
            width,
            height,
            src_layout,
        } = inputs;

        // Sources already in GENERAL are read where they are; see `src_layout`.
        let sampled_layout = if src_layout == vk::ImageLayout::GENERAL {
            vk::ImageLayout::GENERAL
        } else {
            for img in src_images {
                let barrier = vk::ImageMemoryBarrier2::default()
                    .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
                    .src_access_mask(vk::AccessFlags2::NONE)
                    .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                    .dst_access_mask(vk::AccessFlags2::SHADER_READ)
                    .old_layout(src_layout)
                    .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .image(*img)
                    // COLOR, not the plane aspects: for a multi-planar image
                    // that is not disjoint it is the only legal spelling, and it
                    // covers both planes either way.
                    .subresource_range(subresource_color());
                let dep = vk::DependencyInfo::default()
                    .image_memory_barriers(std::slice::from_ref(&barrier));
                unsafe { device.cmd_pipeline_barrier2(cmd, &dep) };
            }
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
        };

        {
            let barrier = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
                .src_access_mask(vk::AccessFlags2::NONE)
                .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .dst_access_mask(vk::AccessFlags2::SHADER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::GENERAL)
                .image(rgba_image)
                .subresource_range(subresource_color());
            let dep =
                vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&barrier));
            unsafe { device.cmd_pipeline_barrier2(cmd, &dep) };
        }

        let y_info = vk::DescriptorImageInfo::default()
            .image_view(y_view)
            .image_layout(sampled_layout);
        let uv_info = vk::DescriptorImageInfo::default()
            .image_view(uv_view)
            .image_layout(sampled_layout);
        let rgba_info = vk::DescriptorImageInfo::default()
            .image_view(rgba_view)
            .image_layout(vk::ImageLayout::GENERAL);

        unsafe {
            device.update_descriptor_sets(
                &[
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.descriptor_set)
                        .dst_binding(0)
                        .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                        .image_info(std::slice::from_ref(&y_info)),
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.descriptor_set)
                        .dst_binding(1)
                        .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                        .image_info(std::slice::from_ref(&uv_info)),
                    vk::WriteDescriptorSet::default()
                        .dst_set(self.descriptor_set)
                        .dst_binding(2)
                        .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                        .image_info(std::slice::from_ref(&rgba_info)),
                ],
                &[],
            );
        }

        let coeffs = range_coefficients(self.range, self.layout);
        // The floats cross as their bit patterns so the uniform is one
        // contiguous write; the shader reads the tail as a `float4`.
        let uniforms: [u32; 8] = [
            width,
            height,
            matrix_id(self.colour_space),
            0,
            coeffs[0].to_bits(),
            coeffs[1].to_bits(),
            coeffs[2].to_bits(),
            coeffs[3].to_bits(),
        ];
        unsafe {
            let ptr = device.map_memory(
                self.uniform_memory,
                0,
                UNIFORM_SIZE,
                vk::MemoryMapFlags::empty(),
            )?;
            std::ptr::copy_nonoverlapping(uniforms.as_ptr(), ptr as *mut u32, uniforms.len());
            device.unmap_memory(self.uniform_memory);
        }

        let groups_x = (width + 7) / 8;
        let groups_y = (height + 7) / 8;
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
            device.cmd_dispatch(cmd, groups_x, groups_y, 1);
        }

        {
            let barrier = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .src_access_mask(vk::AccessFlags2::SHADER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
                .dst_access_mask(vk::AccessFlags2::SHADER_READ)
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .image(rgba_image)
                .subresource_range(subresource_color());
            let dep =
                vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&barrier));
            unsafe { device.cmd_pipeline_barrier2(cmd, &dep) };
        }

        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The uniform is written as four `u32`s, and a constant buffer rounds up
    /// to 16 bytes. If those two ever disagree the shader reads garbage for
    /// `matrix` and silently picks the wrong conversion.
    #[test]
    fn uniform_size_matches_what_dispatch_writes() {
        assert_eq!(UNIFORM_SIZE as usize, std::mem::size_of::<[u32; 8]>());
    }

    /// The converter writes the first image the pass chain reads, so it has the
    /// same match-the-view obligation the passes do.
    #[test]
    fn output_storage_matches_the_pass_format() {
        let expected = format!(
            "[[vk::image_format(\"{}\")]]",
            crate::vulkan::passes::PASS_FORMAT_SLANG
        );
        let src = include_str!("../../shaders/yuv_convert.slang");
        assert!(src.contains(&expected), "expected `{expected}`");
    }

    #[test]
    fn sdr_is_the_default_and_selects_bt709() {
        assert_eq!(ColourSpace::default(), ColourSpace::Sdr709);
        assert_eq!(matrix_id(ColourSpace::Sdr709), 0);
        assert_eq!(matrix_id(ColourSpace::Hdr2100Pq), 1);
    }

    /// What the shader does with the coefficients, so the tests below can ask
    /// where a stored sample lands rather than restating the arithmetic.
    fn luma(coeffs: [f32; 4], stored: f32) -> f32 {
        (stored - coeffs[0]) * coeffs[1]
    }
    fn chroma(coeffs: [f32; 4], stored: f32) -> f32 {
        (stored - coeffs[2]) * coeffs[3]
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    /// The two layouts a decoder here actually produces.
    fn nv12() -> SampleLayout {
        SampleLayout::of(crate::decode::video::VideoFormat::NV12)
    }
    fn p010() -> SampleLayout {
        SampleLayout::of(crate::decode::video::VideoFormat::P010)
    }

    #[test]
    fn the_layout_comes_from_the_decoded_format() {
        assert_eq!(nv12(), SampleLayout::default());
        assert_eq!(p010().bit_depth, 10);
        assert_eq!(p010().container_bits, 16, "P010 is ten bits in sixteen");
    }

    #[test]
    fn full_range_reaches_black_and_white_in_both_layouts() {
        for layout in [nv12(), p010()] {
            let c = range_coefficients(ColourRange::Full, layout);
            let peak = layout.normalised(layout.peak());
            assert!(close(luma(c, 0.0), 0.0), "{layout:?} black");
            assert!(close(luma(c, peak), 1.0), "{layout:?} white");
            let neutral = layout.normalised((1u32 << (layout.bit_depth - 1)) as f32);
            assert!(close(chroma(c, neutral), 0.0), "{layout:?} neutral");
        }
    }

    /// Full-range neutral chroma is 128, not 127.5.
    ///
    /// The shader used to subtract a flat 0.5, which is half a level low and
    /// tints every full-range eight-bit frame by about 0.2%. It is not
    /// visible, but it is wrong, and deriving the centre from the depth fixes
    /// it in passing rather than preserving it on purpose. Worth knowing,
    /// because it means eight-bit output is no longer bit-identical to dumps
    /// taken before this.
    #[test]
    fn full_range_neutral_is_the_real_midpoint() {
        let c = range_coefficients(ColourRange::Full, nv12());
        assert_eq!(c[0], 0.0, "full range needs no luma offset");
        assert_eq!(c[1], 1.0, "eight-bit luma fills its container");
        assert_eq!(c[2], 128.0 / 255.0, "neutral is 128, not 127.5");
        assert_eq!(c[3], 1.0);
    }

    /// The studio levels, stated as levels rather than ratios: eight-bit luma
    /// 16 is black and 235 is white, chroma 128 is neutral, 16 and 240 the
    /// extremes.
    #[test]
    fn limited_range_expands_the_studio_levels() {
        let c = range_coefficients(ColourRange::Limited, nv12());
        assert!(close(luma(c, 16.0 / 255.0), 0.0), "16 is black");
        assert!(close(luma(c, 235.0 / 255.0), 1.0), "235 is white");
        assert!(close(chroma(c, 128.0 / 255.0), 0.0), "128 is neutral");
        assert!(
            close(chroma(c, 16.0 / 255.0), -0.5),
            "16 is the low extreme"
        );
        assert!(
            close(chroma(c, 240.0 / 255.0), 0.5),
            "240 is the high extreme"
        );
    }

    /// The same levels in P010: 64..940 for luma and 512 neutral, each shifted
    /// up six bits because the ten bits are the container's most significant.
    #[test]
    fn limited_range_follows_the_sample_layout() {
        let c = range_coefficients(ColourRange::Limited, p010());
        let stored = |ten_bit: f32| (ten_bit * 64.0) / 65535.0;
        assert!(close(luma(c, stored(64.0)), 0.0), "64 is black");
        assert!(close(luma(c, stored(940.0)), 1.0), "940 is white");
        assert!(close(chroma(c, stored(512.0)), 0.0), "512 is neutral");
    }

    /// The trap this layout type exists for: treating P010 as if its ten bits
    /// filled the word puts white at 1023/65535, which is black.
    #[test]
    fn p010_is_not_read_as_a_ten_bit_container() {
        let as_if_packed = SampleLayout {
            bit_depth: 10,
            container_bits: 10,
        };
        let c = range_coefficients(ColourRange::Full, as_if_packed);
        let real_white = p010().normalised(1023.0);
        assert!(
            luma(c, real_white) > 0.9,
            "the packed reading blows real white out to {}",
            luma(c, real_white)
        );
    }

    /// Reading limited samples as full is the washed-out case, and it is worth
    /// stating how far off it is: black lifts to about six percent.
    #[test]
    fn reading_limited_as_full_lifts_black() {
        let wrong = range_coefficients(ColourRange::Full, nv12());
        let black = luma(wrong, 16.0 / 255.0);
        assert!(
            black > 0.06 && black < 0.07,
            "black read as full lands at {black}"
        );
    }

    /// The shader reads the tail of the uniform as a `float4`, so the
    /// coefficients have to be the last four words of what dispatch writes.
    #[test]
    fn the_shader_reads_the_coefficients_as_a_float4() {
        let src = include_str!("../../shaders/yuv_convert.slang");
        assert!(src.contains("float4 range;"), "range is a float4");
        assert!(
            src.contains("(y_raw - params.range.x) * params.range.y"),
            "luma uses the offset and scale"
        );
        assert!(
            src.contains("(uv_raw.r - params.range.z) * params.range.w"),
            "chroma uses the centre and scale"
        );
    }
}
