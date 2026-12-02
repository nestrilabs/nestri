use anyhow::{Context, Result};
use ash::vk;
use ash::vk::TaggedStructure;

use super::{VkCtx, create_image_view};
use crate::decode::video::VideoFormat;

/// A decoded VA-API picture imported into Vulkan.
///
/// It owns the imported memory and the handles that read it, and nothing
/// else: the RGBA the picture is converted into belongs to the renderer and
/// is reused from frame to frame. It used to belong to the frame, which meant
/// a full-size sixteen-bit allocation and free for every decoded picture.
///
/// Does not implement `Drop`, because destroying it needs the device; the
/// renderer retires it against the timeline value of the submit that read it
/// and calls [`DmaBufFrame::destroy`] once that is reached.
pub struct DmaBufFrame {
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    memory: vk::DeviceMemory,
    pub planes: Planes,
}

/// How a frame's two planes are read.
pub enum Planes {
    /// Each plane is an image over the imported memory, sampled where it lies.
    Direct {
        y_image: vk::Image,
        y_view: vk::ImageView,
        uv_image: vk::Image,
        uv_view: vk::ImageView,
    },
    /// The imported memory as a buffer of linear rows, for a device that
    /// cannot be told the layout a picture was written in. The renderer copies
    /// it into its [`PlaneCopies`] in the same command buffer that converts it.
    Linear {
        buffer: vk::Buffer,
        layout: LinearLayout,
    },
}

/// Where each plane's rows sit in a linear buffer, in bytes.
#[derive(Clone, Copy)]
pub struct LinearLayout {
    pub y_offset: u64,
    pub y_stride: u32,
    pub uv_offset: u64,
    pub uv_stride: u32,
}

impl DmaBufFrame {
    pub fn destroy(&self, device: &ash::Device) {
        unsafe {
            match self.planes {
                Planes::Direct {
                    y_image,
                    y_view,
                    uv_image,
                    uv_view,
                } => {
                    device.destroy_image_view(uv_view, None);
                    device.destroy_image(uv_image, None);
                    device.destroy_image_view(y_view, None);
                    device.destroy_image(y_image, None);
                }
                Planes::Linear { buffer, .. } => device.destroy_buffer(buffer, None),
            }
            // The fd was handed to Vulkan by the import, so freeing the memory
            // is what closes it.
            device.free_memory(self.memory, None);
        }
    }
}

/// The plane formats a video format is read as, with bytes per texel.
fn plane_formats(format: VideoFormat) -> (vk::Format, vk::Format, u32, u32) {
    match format {
        VideoFormat::NV12 => (vk::Format::R8_UNORM, vk::Format::R8G8_UNORM, 1, 2),
        VideoFormat::P010 => (vk::Format::R16_UNORM, vk::Format::R16G16_UNORM, 2, 4),
    }
}

/// Query the size of a DMA-BUF fd.
fn dma_buf_size(fd: i32) -> u64 {
    unsafe {
        let old = libc::lseek(fd, 0, libc::SEEK_CUR);
        let sz = libc::lseek(fd, 0, libc::SEEK_END);
        libc::lseek(fd, old, libc::SEEK_SET);
        sz as u64
    }
}

/// Create a VkImage with external-memory support for DMA-BUF import.
/// `DRM_FORMAT_MOD_INVALID`: the driver declined to name a layout, which is
/// not the same as saying the layout is linear.
pub const DRM_FORMAT_MOD_INVALID: u64 = u64::MAX;
/// `DRM_FORMAT_MOD_LINEAR`: rows one after another, `pitch` bytes apart.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// Whether `format` can be imported in `modifier` on this device.
///
/// Asked before importing, because a modifier the driver does not know is a
/// hard failure at `vkCreateImage` rather than something to discover later,
/// and the plane formats here are not the format the modifier was chosen for:
/// an NV12 surface is imported as an `R8` and an `R8G8` image, and a driver is
/// entitled to support the modifier for one and not the other.
fn modifier_supported(
    instance: &ash::Instance,
    pdevice: vk::PhysicalDevice,
    format: vk::Format,
    modifier: u64,
) -> bool {
    use std::sync::Mutex;

    // Asked for every imported picture, and the answer cannot change while
    // the process runs, so it is asked of the driver once per combination.
    type Key = (u64, vk::Format, u64);
    static KNOWN: Mutex<Vec<(Key, bool)>> = Mutex::new(Vec::new());
    let key = (vk::Handle::as_raw(pdevice), format, modifier);
    if let Some(&(_, known)) = KNOWN.lock().unwrap().iter().find(|(k, _)| *k == key) {
        return known;
    }
    let answer = query_modifier_support(instance, pdevice, format, modifier);
    KNOWN.lock().unwrap().push((key, answer));
    answer
}

fn query_modifier_support(
    instance: &ash::Instance,
    pdevice: vk::PhysicalDevice,
    format: vk::Format,
    modifier: u64,
) -> bool {
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut props = vk::FormatProperties2::default().push(&mut list);
    unsafe { instance.get_physical_device_format_properties2(pdevice, format, &mut props) };
    if list.drm_format_modifier_count == 0 {
        return false;
    }
    let mut entries = vec![
        vk::DrmFormatModifierPropertiesEXT::default();
        list.drm_format_modifier_count as usize
    ];
    list.p_drm_format_modifier_properties = entries.as_mut_ptr();
    let mut props = vk::FormatProperties2::default().push(&mut list);
    unsafe { instance.get_physical_device_format_properties2(pdevice, format, &mut props) };
    entries
        .iter()
        .take(list.drm_format_modifier_count as usize)
        .any(|e| e.drm_format_modifier == modifier)
}

/// Which import path a frame took, for [`note_import_layout`].
#[derive(Clone, Copy)]
enum Import {
    /// Plane images; `usable` when they declare the decoder's modifier.
    Direct { usable: bool, declare: bool },
    /// A buffer of linear rows, copied out.
    Linear,
}

/// Say which layout an import is using, once per change rather than per frame.
///
/// The answer is the same for every picture of a stream, and it is the first
/// thing worth knowing when a decoded picture looks wrong, so it belongs in
/// the log exactly once.
fn note_import_layout(modifier: u64, import: Import, y_format: vk::Format, uv_format: vk::Format) {
    use std::sync::atomic::{AtomicU64, Ordering};

    // The modifier plus which path read it: a change in either is worth a
    // line, and nothing else about this can change within a stream.
    static LAST: AtomicU64 = AtomicU64::new(u64::MAX - 1);
    let path = match import {
        Import::Direct { usable: true, .. } => 1,
        Import::Direct { usable: false, .. } => 0,
        Import::Linear => 2,
    };
    let key = modifier ^ path;
    if LAST.swap(key, Ordering::Relaxed) == key {
        return;
    }

    match import {
        Import::Direct { usable: true, .. } => {
            tracing::info!("importing decoded pictures in DRM modifier {modifier:#018x}");
        }
        Import::Direct { declare: false, .. } => tracing::info!(
            "NESTRI_DMABUF_MODIFIER=0: reading decoded pictures as this driver's own layout, \
             ignoring the modifier {modifier:#018x} they were written in"
        ),
        Import::Direct { .. } if modifier == DRM_FORMAT_MOD_INVALID => tracing::info!(
            "the decoder did not say what layout it wrote; reading pictures as this driver's own"
        ),
        Import::Direct { .. } => tracing::warn!(
            "the decoder wrote these pictures in DRM modifier {modifier:#018x}, which this device \
             will not import for {y_format:?}/{uv_format:?}; reading them as the driver's own \
             layout instead, which is only right by coincidence and looks like blocky corruption \
             in detailed areas when it is not"
        ),
        Import::Linear if modifier == DRM_FORMAT_MOD_LINEAR => tracing::info!(
            "no VK_EXT_image_drm_format_modifier: copying linear decoded pictures out of a buffer"
        ),
        Import::Linear if modifier == DRM_FORMAT_MOD_INVALID => tracing::info!(
            "no VK_EXT_image_drm_format_modifier, and the decoder did not say what layout it \
             wrote: copying decoded pictures out as linear rows"
        ),
        Import::Linear => tracing::warn!(
            "the decoder wrote these pictures in DRM modifier {modifier:#018x}, and without \
             VK_EXT_image_drm_format_modifier this device can only read them as linear rows; \
             expect a scrambled picture"
        ),
    }
}

/// One plane of a decoded surface, as a Vulkan image.
///
/// When `modifier` is known and supported, the image declares it and the plane
/// layout explicitly. That is the only correct way to read a dma-buf whose
/// memory is tiled: `OPTIMAL` means "whatever layout this driver would have
/// chosen", which agrees with what the decoder wrote only by coincidence. It
/// did agree on Intel and did not on AMD, where the result was a picture whose
/// flat areas looked perfect and whose detailed areas were shuffled inside
/// small blocks -- tiling is block-local, so scrambling identical pixels is
/// invisible and scrambling an edge is not.
fn create_external_image(
    device: &ash::Device,
    width: u32,
    height: u32,
    format: vk::Format,
    usage: vk::ImageUsageFlags,
    explicit: Option<(u64, vk::SubresourceLayout)>,
) -> Result<vk::Image> {
    let mut external_info = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);

    let plane_layouts = [explicit.map(|(_, layout)| layout).unwrap_or_default()];
    let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(explicit.map(|(m, _)| m).unwrap_or_default())
        .plane_layouts(&plane_layouts);

    let mut image_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .format(format)
        .tiling(if explicit.is_some() {
            vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
        } else {
            vk::ImageTiling::OPTIMAL
        })
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .samples(vk::SampleCountFlags::TYPE_1)
        .push(&mut external_info);
    if explicit.is_some() {
        image_info = image_info.push(&mut modifier_info);
    }

    unsafe { device.create_image(&image_info, None) }.context("create_external_image")
}

/// Import a DMA-BUF fd into a VkDeviceMemory.
///
/// `type_bits` is what both the fd and every resource bound to it accept;
/// importing into a type one of them rejects makes the bind fail, or worse.
fn import_dma_buf_memory(
    device: &ash::Device,
    type_bits: u32,
    fd_size: u64,
    fd: i32,
) -> Result<vk::DeviceMemory> {
    if type_bits == 0 {
        anyhow::bail!("no memory type accepts both this dma-buf and the resources reading it");
    }
    let mut import_info = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(fd);

    let alloc_info = vk::MemoryAllocateInfo::default()
        .allocation_size(fd_size)
        .memory_type_index(type_bits.trailing_zeros())
        .push(&mut import_info);

    unsafe { device.allocate_memory(&alloc_info, None) }.context("import_dma_buf_memory")
}

/// Owns an fd until Vulkan takes it.
struct ScopedFd(i32);
impl ScopedFd {
    /// Hand the fd over. A successful import owns it from then on, and a
    /// failed one leaves it with us, which is why the caller passes it back
    /// through [`ScopedFd::keep`] on failure.
    fn give(&mut self) -> i32 {
        std::mem::replace(&mut self.0, -1)
    }
    fn keep(&mut self, fd: i32) {
        self.0 = fd;
    }
}
impl Drop for ScopedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

/// The memory types the dma-buf behind `fd` can be imported as.
fn fd_memory_type_bits(ctx: &VkCtx, fd: i32) -> Result<u32> {
    let ext = ash::khr::external_memory_fd::Device::load(&ctx.instance, &ctx.device);
    let mut fd_props = vk::MemoryFdPropertiesKHR::default();
    unsafe {
        ext.get_memory_fd_properties(
            vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
            fd,
            &mut fd_props,
        )
        .context("get_memory_fd_properties")?;
    }
    Ok(fd_props.memory_type_bits)
}

/// Import a decoded DMA-BUF frame.
///
/// With `VK_EXT_image_drm_format_modifier` each plane becomes an image that
/// declares the layout the decoder wrote. Without it -- RADV before GFX9 --
/// there is no way to say that, and the frame is imported as a buffer of
/// linear rows for the renderer to copy out.
pub fn import_dma_buf_frame(
    ctx: &VkCtx,
    raw_fd: i32,
    format: VideoFormat,
    width: u32,
    height: u32,
    offsets: &[usize],
    strides: &[i32],
    modifier: u64,
) -> Result<DmaBufFrame> {
    let mut fd = ScopedFd(raw_fd);
    if ctx.drm_format_modifier {
        import_direct(
            ctx, &mut fd, format, width, height, offsets, strides, modifier,
        )
    } else {
        import_linear(
            ctx, &mut fd, format, width, height, offsets, strides, modifier,
        )
    }
}

fn import_direct(
    ctx: &VkCtx,
    fd: &mut ScopedFd,
    format: VideoFormat,
    width: u32,
    height: u32,
    offsets: &[usize],
    strides: &[i32],
    modifier: u64,
) -> Result<DmaBufFrame> {
    let device = &ctx.device;
    let fd_size = dma_buf_size(fd.0);
    let fd_type_bits = fd_memory_type_bits(ctx, fd.0)?;

    let (y_vk_format, uv_vk_format, y_bpp, uv_bpp) = plane_formats(format);

    let y_img_w = strides[0].max(0) as u32 / y_bpp;
    let uv_img_w = strides.get(1).copied().unwrap_or(0).max(0) as u32 / uv_bpp;
    let y_img_h = height;
    let uv_img_h = height / 2;

    // Whether the layout can be declared at all. A driver that will not take
    // this modifier for these plane formats cannot be told the truth, and
    // guessing is exactly what was wrong before -- so say so rather than
    // quietly producing a picture that is subtly wrong.
    // `NESTRI_DMABUF_MODIFIER=0` goes back to reading the buffer as whatever
    // layout this driver would have chosen. That was the only behaviour there
    // used to be, and it is right on the hardware where the two happen to
    // agree -- worth keeping reachable while the declared path is young.
    let declare = std::env::var("NESTRI_DMABUF_MODIFIER").as_deref() != Ok("0");
    let usable = declare
        && modifier != DRM_FORMAT_MOD_INVALID
        && modifier_supported(&ctx.instance, ctx.pdevice, y_vk_format, modifier)
        && modifier_supported(&ctx.instance, ctx.pdevice, uv_vk_format, modifier);
    note_import_layout(
        modifier,
        Import::Direct { usable, declare },
        y_vk_format,
        uv_vk_format,
    );
    // A plane layout belongs to one image, and each of these images is one
    // plane of the same buffer, so each names its own offset and pitch.
    let plane = |index: usize| vk::SubresourceLayout {
        offset: offsets.get(index).copied().unwrap_or(0) as u64,
        size: 0,
        row_pitch: strides.get(index).copied().unwrap_or(0).max(0) as u64,
        array_pitch: 0,
        depth_pitch: 0,
    };
    let explicit = |index: usize| usable.then(|| (modifier, plane(index)));

    let mut y_image = vk::Image::null();
    let mut uv_image = vk::Image::null();
    let mut y_view = vk::ImageView::null();
    let mut uv_view = vk::ImageView::null();
    let mut memory = vk::DeviceMemory::null();

    let result = (|| -> Result<()> {
        y_image = create_external_image(
            device,
            y_img_w,
            y_img_h,
            y_vk_format,
            vk::ImageUsageFlags::SAMPLED,
            explicit(0),
        )?;
        uv_image = create_external_image(
            device,
            uv_img_w,
            uv_img_h,
            uv_vk_format,
            vk::ImageUsageFlags::SAMPLED,
            explicit(1),
        )?;

        let y_reqs = unsafe { device.get_image_memory_requirements(y_image) };
        let uv_reqs = unsafe { device.get_image_memory_requirements(uv_image) };

        let y_offset = offsets.first().copied().unwrap_or(0) as u64;
        let uv_offset = offsets.get(1).copied().unwrap_or(0) as u64;

        if !y_offset.is_multiple_of(y_reqs.alignment) {
            anyhow::bail!(
                "Y plane offset {} not aligned to {}",
                y_offset,
                y_reqs.alignment
            );
        }
        if !uv_offset.is_multiple_of(uv_reqs.alignment) {
            anyhow::bail!(
                "UV plane offset {} not aligned to {}",
                uv_offset,
                uv_reqs.alignment
            );
        }

        let raw = fd.give();
        memory = import_dma_buf_memory(
            device,
            fd_type_bits & y_reqs.memory_type_bits & uv_reqs.memory_type_bits,
            fd_size,
            raw,
        )
        .inspect_err(|_| fd.keep(raw))?;

        // An image that declared its plane layout already carries the plane's
        // offset there, and binding at that offset again would apply it twice.
        let (y_bind, uv_bind) = if usable {
            (0, 0)
        } else {
            (y_offset, uv_offset)
        };
        unsafe {
            device
                .bind_image_memory(y_image, memory, y_bind)
                .context("bind y image")?;
            device
                .bind_image_memory(uv_image, memory, uv_bind)
                .context("bind uv image")?;
        }

        y_view = create_image_view(device, y_image, y_vk_format, vk::ImageAspectFlags::COLOR)?;
        uv_view = create_image_view(device, uv_image, uv_vk_format, vk::ImageAspectFlags::COLOR)?;
        Ok(())
    })();

    match result {
        Ok(()) => Ok(DmaBufFrame {
            format,
            width,
            height,
            memory,
            planes: Planes::Direct {
                y_image,
                y_view,
                uv_image,
                uv_view,
            },
        }),
        Err(e) => {
            // Destroying a null handle is a no-op, so whatever was not reached
            // needs no special case.
            unsafe {
                device.destroy_image_view(uv_view, None);
                device.destroy_image_view(y_view, None);
                device.destroy_image(uv_image, None);
                device.destroy_image(y_image, None);
                device.free_memory(memory, None);
            }
            Err(e)
        }
    }
}

fn import_linear(
    ctx: &VkCtx,
    fd: &mut ScopedFd,
    format: VideoFormat,
    width: u32,
    height: u32,
    offsets: &[usize],
    strides: &[i32],
    modifier: u64,
) -> Result<DmaBufFrame> {
    let device = &ctx.device;
    let fd_size = dma_buf_size(fd.0);
    let fd_type_bits = fd_memory_type_bits(ctx, fd.0)?;

    let (y_vk_format, uv_vk_format, y_bpp, uv_bpp) = plane_formats(format);
    note_import_layout(modifier, Import::Linear, y_vk_format, uv_vk_format);

    let layout = LinearLayout {
        y_offset: offsets.first().copied().unwrap_or(0) as u64,
        y_stride: strides.first().copied().unwrap_or(0).max(0) as u32,
        uv_offset: offsets.get(1).copied().unwrap_or(0) as u64,
        uv_stride: strides.get(1).copied().unwrap_or(0).max(0) as u32,
    };
    // A copy reads whole texels, so a pitch or offset that splits one cannot
    // be described to it; and the last row of each plane has to be inside the
    // buffer, or the copy reads past the end of someone else's memory.
    let plane_end = |offset: u64, stride: u32, rows: u32| offset + stride as u64 * rows as u64;
    if !layout.y_stride.is_multiple_of(y_bpp)
        || !layout.uv_stride.is_multiple_of(uv_bpp)
        || !layout.y_offset.is_multiple_of(y_bpp as u64)
        || !layout.uv_offset.is_multiple_of(uv_bpp as u64)
        || layout.y_stride < width * y_bpp
        || layout.uv_stride < width.div_ceil(2) * uv_bpp
        || plane_end(layout.y_offset, layout.y_stride, height) > fd_size
        || plane_end(layout.uv_offset, layout.uv_stride, height.div_ceil(2)) > fd_size
    {
        anyhow::bail!(
            "decoded picture layout does not fit its buffer: {width}x{height}, \
             offsets {}/{}, pitches {}/{}, {fd_size} bytes",
            layout.y_offset,
            layout.uv_offset,
            layout.y_stride,
            layout.uv_stride
        );
    }

    let mut external = vk::ExternalMemoryBufferCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::BufferCreateInfo::default()
        .size(fd_size)
        .usage(vk::BufferUsageFlags::TRANSFER_SRC)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .push(&mut external);
    let buffer = unsafe { device.create_buffer(&info, None) }.context("create dma-buf buffer")?;

    let result = (|| -> Result<vk::DeviceMemory> {
        let reqs = unsafe { device.get_buffer_memory_requirements(buffer) };
        let raw = fd.give();
        let memory =
            import_dma_buf_memory(device, fd_type_bits & reqs.memory_type_bits, fd_size, raw)
                .inspect_err(|_| fd.keep(raw))?;
        if let Err(e) = unsafe { device.bind_buffer_memory(buffer, memory, 0) } {
            unsafe { device.free_memory(memory, None) };
            return Err(e).context("bind dma-buf buffer");
        }
        Ok(memory)
    })();

    match result {
        Ok(memory) => Ok(DmaBufFrame {
            format,
            width,
            height,
            memory,
            planes: Planes::Linear { buffer, layout },
        }),
        Err(e) => {
            unsafe { device.destroy_buffer(buffer, None) };
            Err(e)
        }
    }
}

/// Device-local copies of a linear frame's planes, owned by the renderer and
/// rewritten for every frame rather than allocated for each.
///
/// Reuse is safe because a frame is only converted once the submit before it
/// has completed: `render_frame` waits for room before it records anything.
pub struct PlaneCopies {
    format: VideoFormat,
    width: u32,
    height: u32,
    y_image: vk::Image,
    y_memory: vk::DeviceMemory,
    pub y_view: vk::ImageView,
    uv_image: vk::Image,
    uv_memory: vk::DeviceMemory,
    pub uv_view: vk::ImageView,
}

impl PlaneCopies {
    pub fn new(ctx: &VkCtx, format: VideoFormat, width: u32, height: u32) -> Result<Self> {
        let (y_format, uv_format, _, _) = plane_formats(format);
        let usage = vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED;
        let make = |w: u32, h: u32, f: vk::Format| -> Result<_> {
            let (image, memory) = super::create_image(
                &ctx.device,
                &ctx.instance,
                ctx.pdevice,
                w,
                h,
                f,
                vk::ImageTiling::OPTIMAL,
                usage,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )?;
            match create_image_view(&ctx.device, image, f, vk::ImageAspectFlags::COLOR) {
                Ok(view) => Ok((image, memory, view)),
                Err(e) => {
                    unsafe {
                        ctx.device.destroy_image(image, None);
                        ctx.device.free_memory(memory, None);
                    }
                    Err(e)
                }
            }
        };
        let (y_image, y_memory, y_view) = make(width, height, y_format)?;
        let (uv_image, uv_memory, uv_view) =
            match make(width.div_ceil(2), height.div_ceil(2), uv_format) {
                Ok(uv) => uv,
                Err(e) => {
                    unsafe {
                        ctx.device.destroy_image_view(y_view, None);
                        ctx.device.destroy_image(y_image, None);
                        ctx.device.free_memory(y_memory, None);
                    }
                    return Err(e);
                }
            };
        Ok(Self {
            format,
            width,
            height,
            y_image,
            y_memory,
            y_view,
            uv_image,
            uv_memory,
            uv_view,
        })
    }

    /// Whether these copies can hold a frame of this shape.
    pub fn fits(&self, format: VideoFormat, width: u32, height: u32) -> bool {
        self.format == format && self.width == width && self.height == height
    }

    pub fn images(&self) -> [vk::Image; 2] {
        [self.y_image, self.uv_image]
    }

    /// Record the copy of `buffer`'s planes into these images, leaving them in
    /// `GENERAL` and visible to compute reads.
    pub fn record_copy(
        &self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        buffer: vk::Buffer,
        layout: LinearLayout,
    ) {
        let (_, _, y_bpp, uv_bpp) = plane_formats(self.format);
        let range = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);

        // The previous frame's conversion read these; the submit that did so
        // is earlier on this queue, and an execution dependency on everything
        // before is what keeps the copy from overwriting it mid-read.
        let to_dst = |image| {
            vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                .src_access_mask(vk::AccessFlags2::NONE)
                .dst_stage_mask(vk::PipelineStageFlags2::COPY)
                .dst_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .image(image)
                .subresource_range(range)
        };
        let barriers = [to_dst(self.y_image), to_dst(self.uv_image)];
        unsafe {
            device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&barriers),
            )
        };

        let layers = vk::ImageSubresourceLayers::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .layer_count(1);
        let region = |offset: u64, stride: u32, bpp: u32, w: u32, h: u32| {
            vk::BufferImageCopy::default()
                .buffer_offset(offset)
                // In texels, which is why the pitch had to divide evenly.
                .buffer_row_length(stride / bpp)
                .buffer_image_height(h)
                .image_subresource(layers)
                .image_extent(vk::Extent3D {
                    width: w,
                    height: h,
                    depth: 1,
                })
        };
        unsafe {
            device.cmd_copy_buffer_to_image(
                cmd,
                buffer,
                self.y_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region(
                    layout.y_offset,
                    layout.y_stride,
                    y_bpp,
                    self.width,
                    self.height,
                )],
            );
            device.cmd_copy_buffer_to_image(
                cmd,
                buffer,
                self.uv_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[region(
                    layout.uv_offset,
                    layout.uv_stride,
                    uv_bpp,
                    self.width.div_ceil(2),
                    self.height.div_ceil(2),
                )],
            );
        }

        let to_read = |image| {
            vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COPY)
                .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .dst_access_mask(vk::AccessFlags2::SHADER_READ)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .image(image)
                .subresource_range(range)
        };
        let barriers = [to_read(self.y_image), to_read(self.uv_image)];
        unsafe {
            device.cmd_pipeline_barrier2(
                cmd,
                &vk::DependencyInfo::default().image_memory_barriers(&barriers),
            )
        };
    }

    /// Only once nothing in flight reads them.
    pub fn destroy(&self, device: &ash::Device) {
        unsafe {
            device.destroy_image_view(self.uv_view, None);
            device.destroy_image(self.uv_image, None);
            device.free_memory(self.uv_memory, None);
            device.destroy_image_view(self.y_view, None);
            device.destroy_image(self.y_image, None);
            device.free_memory(self.y_memory, None);
        }
    }
}
