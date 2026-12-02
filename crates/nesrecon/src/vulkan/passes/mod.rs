use anyhow::{Context, Result};
use ash::vk;
use std::collections::HashMap;

use crate::vulkan::VkCtx;

pub mod cas;
pub mod deband;
pub mod deblock;
pub mod easu;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PassType {
    Deblock,
    Deband,
    EASU,
    CAS,
}
impl PassType {
    pub fn label(&self) -> &'static str {
        match self {
            PassType::Deblock => "Deblock",
            PassType::Deband => "Deband",
            PassType::EASU => "EASU Upscale",
            PassType::CAS => "CAS Sharpen",
        }
    }

    pub fn default_params(&self) -> HashMap<String, f64> {
        let mut p = HashMap::new();
        match self {
            PassType::Deblock => {
                p.insert("strength".into(), deblock::DEFAULT_STRENGTH);
                p.insert("edgeThreshold".into(), deblock::DEFAULT_EDGE_THRESHOLD);
                p.insert("gridMin".into(), deblock::DEFAULT_GRID_MIN);
                p.insert("gridMax".into(), deblock::DEFAULT_GRID_MAX);
            }
            PassType::Deband => {
                p.insert("threshold".into(), deband::DEFAULT_THRESHOLD);
                p.insert("radius".into(), deband::DEFAULT_RADIUS);
            }
            PassType::EASU => {}
            PassType::CAS => {
                // (dathorse): For CLAUDE: Read the cas.rs comment from mine to see *WHY* it's 0.6 and not some other shit
                p.insert("sharpness".into(), 0.6);
            }
        }
        p
    }

    /// Parse the short name used on the command line and in `run.json`.
    /// Case-insensitive; the labels are for humans, this is for scripts.
    pub fn from_name(name: &str) -> Option<PassType> {
        match name.to_ascii_lowercase().as_str() {
            "deblock" => Some(PassType::Deblock),
            "deband" => Some(PassType::Deband),
            "easu" => Some(PassType::EASU),
            "cas" => Some(PassType::CAS),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            PassType::Deblock => "deblock",
            PassType::Deband => "deband",
            PassType::EASU => "easu",
            PassType::CAS => "cas",
        }
    }

    pub const ALL: &[PassType] = &[
        PassType::Deblock,
        PassType::Deband,
        PassType::EASU,
        PassType::CAS,
    ];
}

#[derive(Debug, Clone)]
pub struct PassConfig {
    pub pass_type: PassType,
    pub enabled: bool,
    pub params: HashMap<String, f64>,
}

pub trait PostProcessPass {
    fn prepare(&mut self, ctx: &VkCtx, input_view: vk::ImageView, input_w: u32, input_h: u32);
    fn output_image(&self) -> vk::Image;
    fn output_image_view(&self) -> vk::ImageView;
    /// The format of `output_image`. Stated per pass rather than assumed,
    /// because a reader of the image needs the byte order and the swapchain
    /// format is not it — every pass here allocates `R8G8B8A8_UNORM`
    /// regardless of what the surface uses.
    fn output_format(&self) -> vk::Format;
    fn output_dims(&self) -> (u32, u32);
    /// Set this pass's parameters. They reach the shader in the root the next
    /// `encode` pushes, so there is nothing to upload and nothing to flush.
    fn set_params(&mut self, params: &HashMap<String, f64>);
    fn encode(&mut self, device: &ash::Device, cmd: vk::CommandBuffer);
    fn last_latency_ns(&self) -> u64;

    /// Free all owned Vulkan resources. Default is a no-op.
    fn destroy(&self, _ctx: &VkCtx) {}

    /// Update the SAMPLED_IMAGE descriptor (binding 0) to point to a new
    /// input view.  Called before every encode when the input frame is a
    /// per-frame DMA-BUF import whose VkImageView changes each frame.
    fn rebind_input(&mut self, _ctx: &VkCtx, _input_view: vk::ImageView) {}
}

pub trait PassFactory: Send {
    fn pass_type(&self) -> PassType;
    fn create(
        &self,
        ctx: &VkCtx,
        surf_w: u32,
        surf_h: u32,
        fmt: vk::Format,
    ) -> Result<Box<dyn PostProcessPass>>;
}

/// The format every pass allocates its output image in.
///
/// Half float, not 8-bit: the chain is three passes deep, and quantising to
/// eight bits between each one manufactures banding that was never in the
/// stream. `R16G16B16A16_SFLOAT` is the widest format Vulkan makes mandatory
/// for storage, colour attachment and linear-filtered sampling all at once, so
/// nothing here has to check for support.
///
/// Stated once, as a constant, for two reasons. A reader of a pass output needs
/// the byte order and the swapchain format is not it. And a graphics pass must
/// declare this same format in its `VkPipelineRenderingCreateInfo`, which is
/// not something to re-derive per pass and get subtly wrong.
pub(crate) const PASS_FORMAT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;

/// The Slang storage-image spelling of [`PASS_FORMAT`].
///
/// A compute pass declares in its shader the format of the image it writes, and
/// Vulkan requires that declaration to match the bound view's format exactly.
/// Nothing in the build checks it — the two live in different files, and they
/// drifted apart the first time `PASS_FORMAT` was widened, leaving deblock
/// writing through an `rgba8unorm` declaration into a half-float view.
/// `shaders_declare_the_pass_format` below is what notices now.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const PASS_FORMAT_SLANG: &str = "rgba16f";

/// The root every pass hands its shader.
///
/// One small payload copied with the draw or dispatch, in place of the uniform
/// buffer each pass used to own — a buffer, its device memory, a map/unmap per
/// change and a dirty flag to decide when to do it, all to carry between 16 and
/// 32 bytes that change at most once a frame. The idea is Sebastian Aaltonen's
/// (*No Graphics API*): root data is a payload, not a resource.
///
/// Vulkan guarantees only 128 bytes of push-constant space, so a root that
/// grows past that stops being portable. Every root here is well inside it and
/// `root_fits` checks the ones we have.
pub(crate) const MAX_ROOT_SIZE: u32 = 128;

/// The bytes of a root, for `cmd_push_constants`.
pub(crate) fn root_bytes<T: bytemuck::Pod>(root: &T) -> &[u8] {
    bytemuck::bytes_of(root)
}

/// A descriptor set layout for a fullscreen graphics pass: the input image and
/// the sampler for it, and nothing else. Every graphics pass in the chain has
/// exactly this shape now that parameters travel in the root, so the bindings
/// are written once here rather than once per pass.
pub(crate) fn graphics_pass_set_layout(ctx: &VkCtx) -> Result<vk::DescriptorSetLayout> {
    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
    ];
    let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    unsafe { ctx.device.create_descriptor_set_layout(&info, None) }
        .context("graphics pass set layout")
}

/// A descriptor set layout for a compute pass: the input image, the storage
/// image it writes, and `extra_sampled` further sampled images at bindings 2
/// onwards (deband's blue-noise table is the only one).
pub(crate) fn compute_pass_set_layout(
    ctx: &VkCtx,
    extra_sampled: u32,
) -> Result<vk::DescriptorSetLayout> {
    let mut bindings = vec![
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
    ];
    for i in 0..extra_sampled {
        bindings.push(
            vk::DescriptorSetLayoutBinding::default()
                .binding(2 + i)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
        );
    }
    let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    unsafe { ctx.device.create_descriptor_set_layout(&info, None) }
        .context("compute pass set layout")
}

/// A pipeline layout carrying one set and one root.
pub(crate) fn pass_pipeline_layout(
    ctx: &VkCtx,
    set_layout: vk::DescriptorSetLayout,
    stage: vk::ShaderStageFlags,
    root_size: u32,
) -> Result<vk::PipelineLayout> {
    debug_assert!(
        root_size <= MAX_ROOT_SIZE,
        "root of {root_size} bytes exceeds the {MAX_ROOT_SIZE} Vulkan guarantees"
    );
    let range = vk::PushConstantRange::default()
        .stage_flags(stage)
        .offset(0)
        .size(root_size);
    let info = vk::PipelineLayoutCreateInfo::default()
        .set_layouts(std::slice::from_ref(&set_layout))
        .push_constant_ranges(std::slice::from_ref(&range));
    unsafe { ctx.device.create_pipeline_layout(&info, None) }.context("pass pipeline layout")
}

/// The sampler every pass binds.
///
/// `NEAREST` with edge clamping, because nothing in the chain samples between
/// texels: every filter here reads exact texels and does its own weighting.
/// A linear sampler silently turned EASU's taps into 2x2 box blurs once — see
/// `easu_texel` in `shaders/easu.slang`.
pub(crate) fn pass_sampler(ctx: &VkCtx) -> Result<vk::Sampler> {
    let info = vk::SamplerCreateInfo::default()
        .mag_filter(vk::Filter::NEAREST)
        .min_filter(vk::Filter::NEAREST)
        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
    unsafe { ctx.device.create_sampler(&info, None) }.context("pass sampler")
}

/// Allocate one descriptor set from the context's pool.
pub(crate) fn pass_descriptor_set(
    ctx: &VkCtx,
    set_layout: vk::DescriptorSetLayout,
) -> Result<vk::DescriptorSet> {
    let layouts = [set_layout];
    let alloc = vk::DescriptorSetAllocateInfo::default()
        .descriptor_pool(ctx.descriptor_pool)
        .set_layouts(&layouts);
    let sets =
        unsafe { ctx.device.allocate_descriptor_sets(&alloc) }.context("pass descriptor set")?;
    Ok(sets[0])
}

/// The pipeline for a fullscreen graphics pass.
///
/// Every such pass draws the same three vertices with the same state and
/// differs only in its fragment shader, so the ~70 lines of `VkGraphicsPipeline`
/// description live here once. Viewport and scissor are dynamic, which is what
/// lets one pipeline serve every output size.
pub(crate) fn fullscreen_pipeline(
    ctx: &VkCtx,
    layout: vk::PipelineLayout,
    vertex_spirv: &[u32],
    vertex_entry: &std::ffi::CStr,
    fragment_spirv: &[u32],
    fragment_entry: &std::ffi::CStr,
    label: &str,
) -> Result<vk::Pipeline> {
    use ash::vk::TaggedStructure;

    let vertex_shader = crate::vulkan::create_shader_module(&ctx.device, vertex_spirv)?;
    let fragment_shader = crate::vulkan::create_shader_module(&ctx.device, fragment_spirv)?;

    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vertex_shader)
            .name(vertex_entry),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fragment_shader)
            .name(fragment_entry),
    ];
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
    let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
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
    let color_blend_att = vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)
        .blend_enable(false);
    let color_blend = vk::PipelineColorBlendStateCreateInfo::default()
        .attachments(std::slice::from_ref(&color_blend_att));
    let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic_state =
        vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
    let formats = [PASS_FORMAT];
    let mut rendering_info =
        vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&formats);

    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&input_assembly)
        .viewport_state(&viewport_state)
        .rasterization_state(&rasterization)
        .multisample_state(&multisample)
        .color_blend_state(&color_blend)
        .dynamic_state(&dynamic_state)
        .layout(layout)
        .push(&mut rendering_info);

    let result = unsafe {
        ctx.device.create_graphics_pipelines(
            vk::PipelineCache::null(),
            std::slice::from_ref(&info),
            None,
        )
    };

    unsafe {
        ctx.device.destroy_shader_module(vertex_shader, None);
        ctx.device.destroy_shader_module(fragment_shader, None);
    }

    let pipes = result
        .map_err(|(_, e)| e)
        .with_context(|| format!("create {label} pipeline"))?;
    Ok(pipes[0])
}

/// The pipeline for a compute pass.
pub(crate) fn compute_pipeline(
    ctx: &VkCtx,
    layout: vk::PipelineLayout,
    spirv: &[u32],
    entry: &std::ffi::CStr,
    label: &str,
) -> Result<vk::Pipeline> {
    let module = crate::vulkan::create_shader_module(&ctx.device, spirv)?;
    let stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(module)
        .name(entry);
    let info = vk::ComputePipelineCreateInfo::default()
        .stage(stage)
        .layout(layout);
    let result = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            std::slice::from_ref(&info),
            None,
        )
    };
    unsafe { ctx.device.destroy_shader_module(module, None) };
    let pipes = result
        .map_err(|(_, e)| e)
        .with_context(|| format!("create {label} pipeline"))?;
    Ok(pipes[0])
}

pub(crate) fn subresource_color() -> vk::ImageSubresourceRange {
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

    /// The Slang name for a Vulkan format, written out independently of
    /// [`PASS_FORMAT_SLANG`] so the two have to agree rather than being the same
    /// value read twice.
    fn slang_name_for(fmt: vk::Format) -> &'static str {
        match fmt {
            vk::Format::R8G8B8A8_UNORM => "rgba8",
            vk::Format::R16G16B16A16_SFLOAT => "rgba16f",
            other => panic!("no Slang storage spelling known for {other:?}"),
        }
    }

    /// `--passes deband` has to reach the pass, and `run.json` records the name,
    /// so the round trip is what a corpus run depends on.
    #[test]
    fn pass_names_round_trip() {
        for pt in PassType::ALL {
            assert_eq!(PassType::from_name(pt.name()), Some(*pt), "{}", pt.name());
        }
    }

    #[test]
    fn deblock_defaults_are_the_documented_ones() {
        let p = PassType::Deblock.default_params();
        assert_eq!(p.get("strength"), Some(&deblock::DEFAULT_STRENGTH));
        assert_eq!(
            p.get("edgeThreshold"),
            Some(&deblock::DEFAULT_EDGE_THRESHOLD)
        );
    }

    /// The grids differ per codec in ways that matter: H.265 never filters a
    /// 4-pixel edge, and its largest unit is four times H.264's. A regression
    /// here is invisible — the filter just works on the wrong pixels.
    #[test]
    fn block_grids_differ_by_codec() {
        use crate::VideoCodec::*;
        assert_eq!(deblock::block_grid_for(H264), Some((4.0, 16.0)));
        assert_eq!(deblock::block_grid_for(H265), Some((8.0, 64.0)));
        assert_eq!(deblock::block_grid_for(AV1), Some((4.0, 64.0)));
        // A wavelet codec has no blocks to find edges between.
        assert_eq!(deblock::block_grid_for(crate::VideoCodec::PyroWave), None);
        // Whatever the codec, the grid has to be a usable range.
        for c in [H264, H265, AV1] {
            let (mn, mx) = deblock::block_grid_for(c).unwrap();
            assert!(mn >= 4.0 && mx >= mn, "{c:?}: {mn}..{mx}");
            assert!(
                mn.log2().fract() == 0.0 && mx.log2().fract() == 0.0,
                "{c:?} not powers of two"
            );
        }
    }

    #[test]
    fn codec_u8_round_trips() {
        use crate::VideoCodec::*;
        // u8::MAX is the "nothing decoded yet" sentinel the app checks for
        // before touching the deblock grid at all.
        assert_eq!(crate::codec_from_u8(u8::MAX), None);
        assert_eq!(crate::codec_from_u8(4), None);
        assert_eq!(crate::codec_from_u8(0), Some(H264));
        assert_eq!(crate::codec_from_u8(1), Some(H265));
        assert_eq!(crate::codec_from_u8(2), Some(AV1));
        assert_eq!(crate::codec_from_u8(3), Some(PyroWave));
    }

    #[test]
    fn deband_defaults_are_the_documented_ones() {
        let p = PassType::Deband.default_params();
        assert_eq!(p.get("threshold"), Some(&deband::DEFAULT_THRESHOLD));
        assert_eq!(p.get("radius"), Some(&deband::DEFAULT_RADIUS));
    }

    #[test]
    fn pass_format_slang_spelling_matches_the_vulkan_format() {
        assert_eq!(PASS_FORMAT_SLANG, slang_name_for(PASS_FORMAT));
    }

    /// Every compute shader that writes a pass output must declare
    /// [`PASS_FORMAT`]. A mismatch is undefined behaviour that no build step and
    /// no metric can see — the image simply contains the wrong thing.
    #[test]
    fn shaders_declare_the_pass_format() {
        let expected = format!("[[vk::image_format(\"{PASS_FORMAT_SLANG}\")]]");
        for (name, src) in [
            (
                "deblock.slang",
                include_str!("../../../shaders/deblock.slang"),
            ),
            (
                "deband.slang",
                include_str!("../../../shaders/deband.slang"),
            ),
        ] {
            assert!(
                src.contains(&expected),
                "{name} does not declare `{expected}`; widening PASS_FORMAT means \
                 widening the shaders that write through it"
            );
        }
    }
}
