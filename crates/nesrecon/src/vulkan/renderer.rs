#[cfg(target_os = "linux")]
use std::os::fd::IntoRawFd;

use anyhow::{Context, Result};
use ash::vk;
use ash::vk::Handle as _;
use ash::vk::TaggedStructure;
use pf_ash::vk::Handle as _;
use std::sync::Arc;
use tokio::sync::Mutex;

use super::VkCtx;
use super::blit::BlitPipeline;
use super::cursor::CursorState;
use super::dmabuf::{DmaBufFrame, PlaneCopies, Planes, import_dma_buf_frame};
use super::yuv_convert::YuvConverter;
use super::{allocate_command_buffer, begin_command_buffer, end_command_buffer};
use crate::decode::video::DecodedFrame;

/// How many frames may be in flight at once.
///
/// One, which is what the fence this replaced could express and the only thing
/// it could express. The timeline makes this a number rather than a structural
/// assumption: raising it changes which value `wait_for_room` waits on and
/// how long the delete queue holds a resource, and nothing else.
pub const FRAMES_IN_FLIGHT: u64 = 1;

/// pixelforge returns handles from its own ash snapshot; the object is the same.
fn legacy_image(image: pf_ash::vk::Image) -> vk::Image {
    vk::Image::from_raw(image.as_raw())
}

fn legacy_layout(layout: pf_ash::vk::ImageLayout) -> vk::ImageLayout {
    vk::ImageLayout::from_raw(layout.as_raw())
}

pub struct FrameSync {
    pub image_available: vk::Semaphore,
    /// Signalled by the render submit and waited on by the present, one per
    /// swapchain image and indexed by the acquired image index.
    ///
    /// Binary, because `vkQueuePresentKHR` takes nothing else — and one each,
    /// because a binary semaphore may not be signalled again while a present
    /// might still be waiting on it. There used to be a single semaphore here,
    /// re-signalled every frame, which the validation layer reports as
    /// `VUID-vkQueueSubmit2-semaphore-03868` and which showed up again as
    /// `SYNC-HAZARD-PRESENT-AFTER-WRITE`: the present of image N was still
    /// holding the semaphore when the submit for image N+1 signalled it. The
    /// old code answered that by destroying and recreating the semaphore on
    /// every path that might have left it in a bad state, which removed the
    /// symptom and not the race.
    pub render_finished: Vec<vk::Semaphore>,
    /// Counts completed submits.
    ///
    /// This replaced a fence, and with it a hazard the fence could not avoid:
    /// a fence has to be reset before the submit that re-signals it, so every
    /// path that bailed out between the wait and the submit had to be checked
    /// for leaving it unsignalled with nothing left to signal it. The comment
    /// that used to sit on the wait explained at length where the reset had to
    /// go and why. A timeline value is only ever raised, so there is no reset
    /// and no such path.
    pub timeline: vk::Semaphore,
    /// The highest value any submit has been told to signal. A frame that bails
    /// out before its submit does not raise it, so the next frame's wait is
    /// already satisfied.
    pub submitted: u64,
}
impl FrameSync {
    pub fn new(device: &ash::Device, swapchain_images: usize) -> Result<Self> {
        let sem_info = vk::SemaphoreCreateInfo::default();
        let mut timeline_type = vk::SemaphoreTypeCreateInfo::default()
            .semaphore_type(vk::SemaphoreType::TIMELINE)
            .initial_value(0);
        let timeline_info = vk::SemaphoreCreateInfo::default().push(&mut timeline_type);
        let mut sync = Self {
            image_available: unsafe { device.create_semaphore(&sem_info, None) }?,
            render_finished: Vec::new(),
            timeline: unsafe { device.create_semaphore(&timeline_info, None) }?,
            submitted: 0,
        };
        sync.resize_for_swapchain(device, swapchain_images);
        Ok(sync)
    }

    /// Rebuild the per-image semaphores for a new swapchain.
    ///
    /// Must be called after every `recreate_swapchain`: the image count can
    /// change, and a semaphore left over from the old swapchain may have been
    /// signalled by a present that no longer has anything to complete against.
    /// `recreate_swapchain` waits for the device to be idle first, so
    /// destroying them here is safe.
    pub fn resize_for_swapchain(&mut self, device: &ash::Device, swapchain_images: usize) {
        unsafe {
            for &sem in &self.render_finished {
                device.destroy_semaphore(sem, None);
            }
        }
        let info = vk::SemaphoreCreateInfo::default();
        self.render_finished = (0..swapchain_images)
            .map(|_| unsafe {
                device
                    .create_semaphore(&info, None)
                    .expect("create render_finished semaphore")
            })
            .collect();
    }

    /// The timeline value every submit up to and including `submitted` has
    /// reached, as the GPU reports it now. Never blocks.
    pub fn completed(&self, device: &ash::Device) -> u64 {
        unsafe { device.get_semaphore_counter_value(self.timeline) }.unwrap_or(0)
    }

    /// Block until there is room for another frame in flight.
    ///
    /// Returns `false` on timeout, which is routine — the caller skips the
    /// frame.
    pub fn wait_for_room(&self, device: &ash::Device, timeout_ns: u64) -> Result<bool> {
        let room_at = self.submitted.saturating_sub(FRAMES_IN_FLIGHT - 1);
        if room_at == 0 {
            return Ok(true);
        }
        let semaphores = [self.timeline];
        let values = [room_at];
        let info = vk::SemaphoreWaitInfo::default()
            .semaphores(&semaphores)
            .values(&values);
        match unsafe { device.wait_semaphores(&info, timeout_ns) } {
            Ok(()) => Ok(true),
            Err(vk::Result::TIMEOUT) => Ok(false),
            Err(e) => Err(e).context("wait_semaphores"),
        }
    }
}

/// Take any newly reported scanout times and fold them into the vblank model.
///
/// Never blocks: the results are read with the availability bit rather than a
/// wait, because this runs on the present thread and a wait here would
/// serialise the frame against the display — which is the stall the measurement
/// exists to observe, not to cause.
/// Timing-queue-full presents tolerated before present timing is retired for
/// the session.
///
/// A total for the session, not a run of consecutive ones. Recovering from such
/// a present rebuilds the swapchain and the next present succeeds, so the
/// failures are never consecutive — counting them that way never reached this
/// limit, and the rebuild-per-frame it was meant to stop ran for the whole
/// session with a `device_wait_idle` in each one.
///
/// Above one, because a burst at startup is ordinary: the swapchain is built
/// several times before the first frame and the queue belongs to whichever one
/// is current. Low all the same — timing is an optimisation, and a driver still
/// refusing after this many is not going to start.
const PRESENT_TIMING_FULL_LIMIT: u32 = 8;

fn poll_present_timing(ctx: &mut VkCtx) {
    let Some(feedback) = ctx.present_feedback.as_mut() else {
        return;
    };

    let mut samples = Vec::new();
    feedback.poll(
        &ctx.instance,
        &ctx.device,
        ctx.device_clock.as_ref(),
        &mut samples,
    );
    let interval = feedback.refresh_interval();
    let healthy = feedback.healthy();

    ctx.vblank.set_nominal_interval(interval);
    for sample in samples {
        ctx.vblank.add_sample(sample);
    }

    // A source that has stopped working is dropped rather than kept alive
    // producing nothing.
    if !healthy {
        ctx.present_feedback = None;
        ctx.vblank.reset_phase();
    }
}

/// Resources whose destruction has to wait for the GPU to be done with them.
///
/// Each entry carries the timeline value that makes it safe to free: once
/// `FrameSync::completed` has reached it, the submit that used the resource has
/// finished. The pattern is `NoGraphicsAPI`'s `DeleteQueue` — the application
/// names a timeline point and the queue does the rest — and it replaces the
/// arrangement where each kind of resource carried its own one-frame deferral
/// and its own argument for why one frame was enough.
#[derive(Default)]
pub struct DeleteQueue {
    entries: Vec<(u64, Retired)>,
}

enum Retired {
    CommandBuffer(vk::CommandBuffer),
    /// Held only so that dropping it is what releases the DPB slot, which is
    /// why nothing reads the picture back out.
    Picture(#[allow(dead_code)] HeldPicture),
    /// An imported VA-API picture: its memory, and the dma-buf with it.
    DmaBuf(DmaBufFrame),
}

/// A decoded picture on this device, sampled in place.
///
/// Either decoder's: both hand over images the renderer must not outlive, so
/// both are held, retired and released by exactly the same rules.
pub enum HeldPicture {
    /// The Vulkan Video decoder's own picture, through per-plane views.
    Vulkan(crate::decode::video::VulkanPicture),
    /// nespyro's three planes, readable once their timeline point is reached.
    PyroWave(crate::decode::video::PyroPicture),
}

impl DeleteQueue {
    /// Hold `cmd` until the submit signalling `after` has completed.
    pub fn free_command_buffer_after(&mut self, after: u64, cmd: vk::CommandBuffer) {
        self.entries.push((after, Retired::CommandBuffer(cmd)));
    }

    /// Hold a decoded picture — and with it the DPB slot it pins — until the
    /// submit that sampled it has completed.
    ///
    /// Dropping is what releases the slot. Without the delay the decoder can
    /// hand the slot to the next picture while the GPU is still reading it;
    /// without the release at all the vector only grows, and nothing blocks,
    /// because a decoder out of DPB slots allocates another pool image rather
    /// than waiting. That failure is a silent ~180 MB/s VRAM leak at 1080p60
    /// which takes the machine down rather than raising anything.
    pub fn retire_picture_after(&mut self, after: u64, picture: HeldPicture) {
        self.entries.push((after, Retired::Picture(picture)));
    }

    /// Hold an imported VA-API picture until the submit signalling `after` has
    /// completed.
    ///
    /// These used to sit in a one-deep `pending_destroy` slot that was freed
    /// on the next import, with nothing tying it to the GPU. A frame whose
    /// wait for room timed out -- a GPU already more than 100 ms behind --
    /// left the previous submit running while the next import freed the
    /// memory it was sampling: a GPU page fault, which older amdgpu answers by
    /// taking the whole machine down.
    pub fn retire_dma_buf_after(&mut self, after: u64, frame: DmaBufFrame) {
        self.entries.push((after, Retired::DmaBuf(frame)));
    }

    /// Free everything the GPU has finished with.
    pub fn drain(&mut self, device: &ash::Device, pool: vk::CommandPool, completed: u64) {
        self.entries.retain_mut(|(after, retired)| {
            if *after > completed {
                return true;
            }
            match retired {
                Retired::CommandBuffer(cmd) => unsafe {
                    device.free_command_buffers(pool, &[*cmd]);
                },
                // Dropped by `retain_mut` returning false.
                Retired::Picture(_) => {}
                Retired::DmaBuf(frame) => frame.destroy(device),
            }
            false
        });
    }

    /// Free everything regardless of the timeline. Only valid once the device
    /// is idle, which is the caller's obligation.
    pub fn drain_all(&mut self, device: &ash::Device, pool: vk::CommandPool) {
        self.drain(device, pool, u64::MAX);
    }
}

pub struct RenderState {
    /// Where the last frame's time went. See [].
    pub phases: RenderPhases,
    pub blit: BlitPipeline,
    // The placeholder's image and memory, held for as long as its view is.
    #[allow(dead_code)]
    frame_image: vk::Image,
    #[allow(dead_code)]
    frame_image_memory: vk::DeviceMemory,
    frame_image_view: vk::ImageView,
    descriptor_set: vk::DescriptorSet,
    pub frame_width: u32,
    pub frame_height: u32,
    pub needs_upload: bool,
    // DMA-BUF path
    pub yuv_converter: YuvConverter,
    /// The newest imported VA-API picture, until it has been converted.
    /// Retired as soon as it is, exactly like `vulkan_yuv`: its pixels are in
    /// `rgba_target` from then on, and holding it only holds a decoder surface.
    current_dma_buf: Option<DmaBufFrame>,
    /// VA-API pictures displaced or converted this cycle, waiting to be tagged
    /// with the timeline value of the submit that last read them. The
    /// `retired_pictures` of the DMA-BUF path.
    retired_dma: Vec<DmaBufFrame>,
    /// Where a linear VA-API picture is copied to before conversion, on a
    /// device that cannot import it as images. Reused across frames.
    plane_copies: Option<PlaneCopies>,
    /// Resources the GPU may still be using, each tagged with the timeline
    /// value that releases it.
    deletes: DeleteQueue,
    // Shared-device Vulkan decode path: the decoder's own picture, sampled in
    // place. Holding it pins a DPB slot, so it is released as soon as the GPU is
    // known to be done with it — see `retired_pictures`.
    vulkan_yuv: Option<HeldPicture>,
    // Pictures already sampled into `rgba_target`, but possibly still being read
    // by a submitted command buffer. Released once the frame fence signals.
    //
    // A list rather than a single slot because the fence wait can time out and
    // return early, leaving nothing released while new pictures still arrive; on
    // a healthy frame it holds at most one.
    retired_pictures: Vec<HeldPicture>,
    // The timeline point the next submit has to wait on before it samples a
    // picture: set when a PyroWave frame is converted, since nespyro's planes
    // are only valid once it is reached. Vulkan Video pictures are complete
    // before they are handed over and need none.
    pending_wait: Option<(vk::Semaphore, u64)>,
    // Whether the last frame imported is converted into `rgba_target` -- a
    // Vulkan Video, PyroWave or VA-API picture -- and so whether that is what
    // should be blitted on a tick with no new frame. Not a check on the held
    // picture: that is retired as soon as it has been sampled, so it is only
    // ever briefly there.
    on_rgba_path: bool,
    // Renderer-owned RGBA output every GPU decode path converts into
    // (image, memory, view, w, h).
    rgba_target: Option<(vk::Image, vk::DeviceMemory, vk::ImageView, u32, u32)>,
}

/// The latest decoded frame delivered as two plane images on our device.
#[derive(Clone, Copy)]
struct VulkanYuv {
    y_image: vk::Image,
    y_view: vk::ImageView,
    uv_image: vk::Image,
    uv_view: vk::ImageView,
    width: u32,
    height: u32,
}
fn subresource_color() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .base_mip_level(0)
        .level_count(1)
        .base_array_layer(0)
        .layer_count(1)
}
impl RenderState {
    pub fn new(ctx: &VkCtx) -> Result<Self> {
        let blit = BlitPipeline::new(ctx)?;
        let yuv_converter = YuvConverter::new(ctx)?;

        let tw: u32 = 640;
        let th: u32 = 480;

        // The placeholder blitted until the first picture is converted: black.
        let (frame_image, frame_image_memory) = super::create_image(
            &ctx.device,
            &ctx.instance,
            ctx.pdevice,
            tw,
            th,
            vk::Format::R8G8B8A8_UNORM,
            vk::ImageTiling::OPTIMAL,
            vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )?;

        // Transition initial frame image to SHADER_READ_ONLY (will show black until first frame)
        {
            let cmd = allocate_command_buffer(&ctx.device, ctx.command_pool)?;
            begin_command_buffer(&ctx.device, cmd)?;
            let barrier = vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
                .src_access_mask(vk::AccessFlags2::NONE)
                .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
                .dst_access_mask(vk::AccessFlags2::SHADER_READ)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .image(frame_image)
                .subresource_range(subresource_color());
            let dep =
                vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&barrier));
            unsafe { ctx.device.cmd_pipeline_barrier2(cmd, &dep) };
            end_command_buffer(&ctx.device, cmd)?;
            super::submit_and_wait(&ctx.device, ctx.graphics_queue, &ctx.queue_lock, cmd)?;
            unsafe { ctx.device.free_command_buffers(ctx.command_pool, &[cmd]) };
        }

        let frame_image_view = super::create_image_view(
            &ctx.device,
            frame_image,
            vk::Format::R8G8B8A8_UNORM,
            vk::ImageAspectFlags::COLOR,
        )?;

        let descriptor_set = {
            let layouts = [blit.descriptor_set_layout];
            let alloc_info = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(ctx.descriptor_pool)
                .set_layouts(&layouts);
            let sets = unsafe { ctx.device.allocate_descriptor_sets(&alloc_info) }
                .context("allocate descriptor sets")?;
            sets[0]
        };

        {
            let image_info = vk::DescriptorImageInfo::default()
                .image_view(frame_image_view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            let sampler_info = vk::DescriptorImageInfo::default().sampler(blit.sampler);
            let writes = [
                vk::WriteDescriptorSet::default()
                    .dst_set(descriptor_set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(std::slice::from_ref(&image_info)),
                vk::WriteDescriptorSet::default()
                    .dst_set(descriptor_set)
                    .dst_binding(1)
                    .descriptor_type(vk::DescriptorType::SAMPLER)
                    .image_info(std::slice::from_ref(&sampler_info)),
            ];
            unsafe { ctx.device.update_descriptor_sets(&writes, &[]) };
        }

        Ok(Self {
            phases: RenderPhases::default(),
            blit,
            frame_image,
            frame_image_memory,
            frame_image_view,
            descriptor_set,
            frame_width: tw,
            frame_height: th,
            needs_upload: false,
            yuv_converter,
            current_dma_buf: None,
            retired_dma: Vec::new(),
            plane_copies: None,
            deletes: DeleteQueue::default(),
            vulkan_yuv: None,
            retired_pictures: Vec::new(),
            pending_wait: None,
            on_rgba_path: false,
            rgba_target: None,
        })
    }

    /// Give up whatever decoded picture is held, because a newer one replaces
    /// it or the stream has moved to another decoder.
    ///
    /// A picture pins a DPB slot or a decoder surface, so it must not be sat
    /// on once nothing will sample it. Retired rather than dropped: nothing may
    /// have read it, but the retired lists are released at a point where the
    /// GPU is known to be done, and one route for both cases is simpler than
    /// reasoning about which this is.
    fn retire_held(&mut self) {
        if let Some(old) = self.vulkan_yuv.take() {
            self.retired_pictures.push(old);
        }
        if let Some(old) = self.current_dma_buf.take() {
            self.retired_dma.push(old);
        }
    }

    pub fn import_frame(&mut self, ctx: &VkCtx, frame_data: DecodedFrame) -> Result<()> {
        match frame_data {
            DecodedFrame::Vulkan(picture) => {
                self.frame_width = picture.frame.width();
                self.frame_height = picture.frame.height();
                let sample_layout = match picture.frame.bit_depth() {
                    pixelforge::encoder::BitDepth::Eight => crate::SampleLayout::default(),
                    pixelforge::encoder::BitDepth::Ten => crate::SampleLayout {
                        bit_depth: 10,
                        container_bits: 16,
                    },
                    other => anyhow::bail!("Vulkan decode path has no layout for {other:?}"),
                };
                self.retire_held();
                self.vulkan_yuv = Some(HeldPicture::Vulkan(picture));
                self.on_rgba_path = true;
                self.needs_upload = true;
                self.yuv_converter.set_sample_layout(sample_layout);
                Ok(())
            }
            DecodedFrame::PyroWave(picture) => {
                self.frame_width = picture.frame.width;
                self.frame_height = picture.frame.height;
                // Held exactly like a Vulkan Video picture.
                self.retire_held();
                self.vulkan_yuv = Some(HeldPicture::PyroWave(picture));
                self.on_rgba_path = true;
                self.needs_upload = true;
                // Sixteen-bit planes that fill their container.
                self.yuv_converter.set_sample_layout(crate::SampleLayout {
                    bit_depth: 16,
                    container_bits: 16,
                });
                Ok(())
            }
            #[cfg(target_os = "linux")]
            DecodedFrame::DmaBuf {
                fd,
                format,
                width,
                height,
                offsets,
                strides,
                modifier,
            } => {
                let raw_fd = fd.into_raw_fd();
                let offsets_usize: Vec<usize> = offsets.iter().map(|&o| o as usize).collect();
                let strides_i32: Vec<i32> = strides.iter().map(|&s| s as i32).collect();
                let dmabuf_frame = import_dma_buf_frame(
                    ctx,
                    raw_fd,
                    format,
                    width,
                    height,
                    &offsets_usize,
                    &strides_i32,
                    modifier,
                )?;

                self.frame_width = width;
                self.frame_height = height;
                // Taken from the frame rather than configured: the decoder
                // decides this, per stream, and the renderer is the only place
                // that sees what it decided.
                self.yuv_converter
                    .set_sample_layout(crate::SampleLayout::of(format));
                self.retire_held();
                self.current_dma_buf = Some(dmabuf_frame);
                self.on_rgba_path = true;
                self.needs_upload = true;
                Ok(())
            }
        }
    }

    /// Perform the actual GPU upload/conversion. Must be called inside render_frame
    /// before the blit pass. Returns the image view to use for blit sampling.
    /// Ensure the Vulkan-path RGBA output image exists at `w`x`h`, returning its
    /// image and view. Recreated when the dimensions change.
    fn ensure_rgba_target(
        &mut self,
        ctx: &VkCtx,
        w: u32,
        h: u32,
    ) -> Result<(vk::Image, vk::ImageView)> {
        if let Some((img, _, view, cw, ch)) = self.rgba_target {
            if cw == w && ch == h {
                return Ok((img, view));
            }
            unsafe {
                ctx.device.destroy_image_view(view, None);
                if let Some((i, m, _, _, _)) = self.rgba_target.take() {
                    ctx.device.destroy_image(i, None);
                    ctx.device.free_memory(m, None);
                }
            }
        }
        let (image, memory) = super::create_image(
            &ctx.device,
            &ctx.instance,
            ctx.pdevice,
            w,
            h,
            // The format the convert shader declares this storage image as,
            // and the one `probe_signal` reads it back as. It was
            // `R8G8B8A8_UNORM` while both of those said `rgba16f`: a storage
            // write through a mismatched declared format is undefined, and
            // eight bits a channel threw away what a ten-bit or HDR stream
            // carried before any pass saw it.
            super::passes::PASS_FORMAT,
            vk::ImageTiling::OPTIMAL,
            vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::SAMPLED,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )?;
        let view = super::create_image_view(
            &ctx.device,
            image,
            super::passes::PASS_FORMAT,
            vk::ImageAspectFlags::COLOR,
        )?;
        self.rgba_target = Some((image, memory, view, w, h));
        Ok((image, view))
    }

    /// Point the blit at `view`.
    fn bind_blit_source(&self, ctx: &VkCtx, view: vk::ImageView) {
        let image_info = vk::DescriptorImageInfo::default()
            .image_view(view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let write = vk::WriteDescriptorSet::default()
            .dst_set(self.descriptor_set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .image_info(std::slice::from_ref(&image_info));
        unsafe {
            ctx.device
                .update_descriptor_sets(std::slice::from_ref(&write), &[])
        };
    }

    /// Perform the actual GPU upload/conversion. Must be called inside render_frame
    /// before the blit pass. Returns the image view to use for blit sampling.
    pub fn process_frame(&mut self, ctx: &VkCtx, cmd: vk::CommandBuffer) -> Result<vk::ImageView> {
        // Shared-device Vulkan path: convert the decoder's own picture, sampled
        // through its per-plane views, straight into RGBA. Its layout decides
        // whether it is read where it lies (`GENERAL`, the zero-copy path) or
        // transitioned first (a private copy the frame owns).
        //
        // Copied out of the picture rather than borrowed from it, so the
        // `&mut self` below is free to build the RGBA target.
        if let Some(HeldPicture::PyroWave(p)) = self.vulkan_yuv.as_ref() {
            let f = &p.frame;
            let (width, height) = (f.width, f.height);
            let inputs = (
                f.y.view,
                f.cb.view,
                f.cr.view,
                u32::from(f.chroma == nespyro::Chroma::Yuv420),
                (f.ready.semaphore, f.ready.value),
            );
            let (rgba_image, rgba_view) = self.ensure_rgba_target(ctx, width, height)?;
            let (y_view, cb_view, cr_view, chroma_shift, ready) = inputs;
            self.yuv_converter.dispatch_planar(
                ctx,
                cmd,
                super::yuv_convert::PlanarInputs {
                    y_view,
                    cb_view,
                    cr_view,
                    chroma_shift,
                    rgba_image,
                    rgba_view,
                    width,
                    height,
                },
            )?;
            // The planes are only written once nespyro's point is reached; the
            // submit carrying this conversion waits for it.
            self.pending_wait = Some(ready);
            if let Some(sampled) = self.vulkan_yuv.take() {
                self.retired_pictures.push(sampled);
            }
            self.bind_blit_source(ctx, rgba_view);
            return Ok(rgba_view);
        }
        if let Some((picture_image, y_view, uv_view, src_layout, width, height)) =
            self.vulkan_yuv.as_ref().and_then(|p| match p {
                HeldPicture::Vulkan(p) => Some((
                    legacy_image(p.frame.image()),
                    p.y_view,
                    p.uv_view,
                    legacy_layout(p.frame.layout()),
                    p.frame.width(),
                    p.frame.height(),
                )),
                HeldPicture::PyroWave(_) => None,
            })
        {
            let (rgba_image, rgba_view) = self.ensure_rgba_target(ctx, width, height)?;
            self.yuv_converter.dispatch_views(
                ctx,
                cmd,
                super::yuv_convert::ConvertInputs {
                    src_images: std::slice::from_ref(&picture_image),
                    y_view,
                    uv_view,
                    rgba_image,
                    rgba_view,
                    width,
                    height,
                    src_layout,
                },
            )?;

            // Sampled: its pixels are in `rgba_target` now, which is what later
            // ticks blit. Retire it so the DPB slot goes back one frame sooner,
            // and so a stream that stops delivering does not leave a slot pinned
            // for as long as the last picture stays on screen.
            if let Some(sampled) = self.vulkan_yuv.take() {
                self.retired_pictures.push(sampled);
            }

            let image_info = vk::DescriptorImageInfo::default()
                .image_view(rgba_view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            let write = vk::WriteDescriptorSet::default()
                .dst_set(self.descriptor_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(std::slice::from_ref(&image_info));
            unsafe {
                ctx.device
                    .update_descriptor_sets(std::slice::from_ref(&write), &[])
            };
            return Ok(rgba_view);
        }
        if let Some(dma) = self.current_dma_buf.take() {
            // DMA-BUF path: convert into the renderer's RGBA, then retire the
            // picture like any other sampled one. It used to stay held, and be
            // re-blitted from its own RGBA, until the next import replaced it.
            let (width, height) = (dma.width, dma.height);
            let converted =
                self.ensure_rgba_target(ctx, width, height)
                    .and_then(|(rgba_image, rgba_view)| {
                        let (src_images, y_view, uv_view, src_layout) = match dma.planes {
                            Planes::Direct {
                                y_image,
                                y_view,
                                uv_image,
                                uv_view,
                            } => (
                                [y_image, uv_image],
                                y_view,
                                uv_view,
                                // Arrives with no defined layout; discard-transition it.
                                vk::ImageLayout::UNDEFINED,
                            ),
                            Planes::Linear { buffer, layout } => {
                                if !self
                                    .plane_copies
                                    .as_ref()
                                    .is_some_and(|c| c.fits(dma.format, width, height))
                                {
                                    // Nothing in flight reads the old copies: the
                                    // wait at the top of `render_frame` has passed.
                                    if let Some(old) = self.plane_copies.take() {
                                        old.destroy(&ctx.device);
                                    }
                                    self.plane_copies =
                                        Some(PlaneCopies::new(ctx, dma.format, width, height)?);
                                }
                                let copies = self.plane_copies.as_ref().expect("just ensured");
                                copies.record_copy(&ctx.device, cmd, buffer, layout);
                                (
                                    copies.images(),
                                    copies.y_view,
                                    copies.uv_view,
                                    // `record_copy` leaves them readable here.
                                    vk::ImageLayout::GENERAL,
                                )
                            }
                        };
                        self.yuv_converter.dispatch_views(
                            ctx,
                            cmd,
                            super::yuv_convert::ConvertInputs {
                                src_images: &src_images,
                                y_view,
                                uv_view,
                                rgba_image,
                                rgba_view,
                                width,
                                height,
                                src_layout,
                            },
                        )?;
                        Ok(rgba_view)
                    });
            // Retired whether or not the conversion was recorded: either way it
            // is released against this cycle's submit, never sooner.
            self.retired_dma.push(dma);
            let rgba_view = converted?;
            self.bind_blit_source(ctx, rgba_view);
            Ok(rgba_view)
        } else {
            // Nothing decoded to convert: show the placeholder.
            self.bind_blit_source(ctx, self.frame_image_view);
            Ok(self.frame_image_view)
        }
    }
}

/// Render and present one frame. `Ok(false)` means nothing was presented — the
/// swapchain was out of date, or the previous frame's fence had not signalled —
/// which is routine and not an error.
///
/// The caller must not treat a frame it handed in as having reached the screen
/// unless this returns `Ok(true)`. It was returning `()`, and a frame consumed
/// on a cycle that bailed out before the submit shifted every later frame's
/// ordinal by one — invisibly, because the ordinals stayed contiguous.
/// Where a frame's time went, split into waiting and working.
///
/// The distinction is the point. A redraw at sixty frames a second takes about
/// 16.7 ms wall clock whatever the GPU is doing, because the top of the render
/// path blocks twice -- once for a frame slot and once for a swapchain image --
/// and those waits expand to fill whatever the display and the stream leave
/// over. Reading that total as the cost of drawing a frame says a 2 ms frame
/// costs 16.7 ms, which is wrong by the entire idle time and wrong in the
/// direction that makes a pacer hold frames it should have drawn.
#[derive(Debug, Clone, Copy, Default)]
pub struct RenderPhases {
    /// Blocked waiting for a frame slot to come free.
    pub wait_ms: f64,
    /// Blocked waiting for the compositor to hand over an image.
    pub acquire_ms: f64,
    /// Recording and submitting, which is real CPU work.
    pub record_ms: f64,
    /// In `vkQueuePresentKHR`. Blocks under FIFO, does not under MAILBOX.
    pub present_ms: f64,
    /// What the GPU spent, from its own timestamps. Lags a frame, and is zero
    /// where the post-processing chain is empty or timestamps are unsupported.
    pub gpu_ms: f64,
}

impl RenderPhases {
    /// What it actually costs to get a frame from released to on the GPU's
    /// queue and finished -- which is what a pacer needs, and is the one
    /// number that is not inflated by how long the previous frame was idle.
    pub fn work_ms(&self) -> f64 {
        self.record_ms + self.gpu_ms
    }

    /// Everything, including the waiting. What the wall clock says.
    pub fn total_ms(&self) -> f64 {
        self.wait_ms + self.acquire_ms + self.record_ms + self.present_ms
    }
}

pub fn render_frame(
    ctx: &mut VkCtx,
    sync: &mut FrameSync,
    state: &mut RenderState,
    pp: Option<&mut super::postprocess::PostProcessChain>,
    overlay: Option<&mut dyn crate::Overlay>,
    cursor: Option<(&super::cursor::CursorRenderer, &super::cursor::CursorState)>,
    window: &dyn crate::PresentSurface,
) -> Result<bool> {
    // Wait until there is room for another frame in flight. Nothing is reset
    // here and nothing needs to be: a frame that bails out below simply never
    // raises `submitted`, so the next frame's wait is already satisfied.
    let frame_start = std::time::Instant::now();
    if !sync.wait_for_room(&ctx.device, 100_000_000)? {
        return Ok(false);
    }
    let after_wait = std::time::Instant::now();

    // Everything the GPU has finished with can now go.
    let completed = sync.completed(&ctx.device);
    state
        .deletes
        .drain(&ctx.device, ctx.command_pool, completed);

    // Pictures still staged here belong to a cycle that did not reach its
    // submit — every return above this point is before the frame is processed,
    // so in practice this is empty, and if it is not then nothing ever read
    // them. Either way the wait above has passed, so releasing them is safe.
    state.retired_pictures.clear();
    for frame in state.retired_dma.drain(..) {
        frame.destroy(&ctx.device);
    }

    // Acquire swapchain image (500ms timeout — gives compositor time after recreation)
    let acquire_start = std::time::Instant::now();
    let (image_index, _suboptimal) = unsafe {
        match ctx.swapchain_loader.acquire_next_image(
            ctx.swapchain,
            500_000_000,
            sync.image_available,
            vk::Fence::null(),
        ) {
            Ok(r) => r,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) | Err(vk::Result::SUBOPTIMAL_KHR) => {
                if let Err(e) = ctx.recreate_swapchain(window) {
                    tracing::error!("swapchain recreate: {e}");
                }
                sync.resize_for_swapchain(&ctx.device, ctx.swapchain_images.len());
                window.request_redraw();
                return Ok(false);
            }
            Err(e) => {
                // Logged, not swallowed. This arm is reached when acquire times
                // out, which is what a swapchain whose images have all leaked
                // looks like from here — the failure that matters is the one
                // that leaked them, and staying silent here is what let it run
                // for a whole session without leaving a trace.
                tracing::warn!("acquire_next_image failed: {e:?}");
                window.request_redraw();
                return Ok(false);
            }
        }
    };
    let after_acquire = std::time::Instant::now();

    let swapchain_image = ctx.swapchain_images[image_index as usize];
    let swapchain_view = ctx.swapchain_views[image_index as usize];

    let cmd = allocate_command_buffer(&ctx.device, ctx.command_pool)?;
    begin_command_buffer(&ctx.device, cmd)?;

    // Process frame upload / conversion
    let blit_source_view = if state.needs_upload {
        let view = state.process_frame(ctx, cmd)?;
        state.needs_upload = false;
        view
    } else if state.on_rgba_path {
        // GPU decode path, no new frame this tick: re-blit the last converted RGBA
        // (renderer-owned and stable) rather than re-reading a ring slot the
        // decoder may have recycled.
        state
            .rgba_target
            .map(|(_, _, view, _, _)| view)
            .unwrap_or(state.frame_image_view)
    } else {
        state.frame_image_view
    };

    // Run post-process chain
    if let Some(chain) = pp {
        let surf_w = ctx.swapchain_extent.width;
        let surf_h = ctx.swapchain_extent.height;
        let game_w = state.frame_width;
        let game_h = state.frame_height;
        let chain_out = chain.process(
            ctx,
            cmd,
            blit_source_view,
            game_w,
            game_h,
            surf_w,
            surf_h,
            ctx.swapchain_format,
        );
        if let Some(chain_view) = chain_out {
            let image_info = vk::DescriptorImageInfo::default()
                .image_view(chain_view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            let write = vk::WriteDescriptorSet::default()
                .dst_set(state.descriptor_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(std::slice::from_ref(&image_info));
            unsafe {
                ctx.device
                    .update_descriptor_sets(std::slice::from_ref(&write), &[])
            };
        } else {
            // Reset to frame image when chain is disabled
            let image_info = vk::DescriptorImageInfo::default()
                .image_view(blit_source_view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            let write = vk::WriteDescriptorSet::default()
                .dst_set(state.descriptor_set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(std::slice::from_ref(&image_info));
            unsafe {
                ctx.device
                    .update_descriptor_sets(std::slice::from_ref(&write), &[])
            };
        }
    }

    let device = &ctx.device;

    // Transition swapchain to color attachment.
    //
    // `srcStageMask` is COLOR_ATTACHMENT_OUTPUT, not TOP_OF_PIPE, because that
    // is the stage the submit waits for `image_available` at. A transition at
    // TOP_OF_PIPE has no execution dependency with that wait, so it may write
    // the image's layout while the presentation engine is still reading it —
    // `SYNC-HAZARD-WRITE-AFTER-READ`, with the layer naming
    // `vkAcquireNextImageKHR` as the prior access.
    {
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .src_access_mask(vk::AccessFlags2::NONE)
            .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .image(swapchain_image)
            .subresource_range(subresource_color());
        let dep =
            vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&barrier));
        unsafe { device.cmd_pipeline_barrier2(cmd, &dep) };
    }

    // Render
    {
        let color_attachments = [vk::RenderingAttachmentInfo::default()
            .image_view(swapchain_view)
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
                extent: ctx.swapchain_extent,
            })
            .layer_count(1)
            .color_attachments(&color_attachments);

        unsafe {
            device.cmd_begin_rendering(cmd, &rendering_info);
            device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, state.blit.pipeline);

            // Compute letterboxed viewport to preserve aspect ratio
            let sw = ctx.swapchain_extent.width as f64;
            let sh = ctx.swapchain_extent.height as f64;
            let fw = state.frame_width as f64;
            let fh = state.frame_height as f64;
            let (vx, vy, vw, vh) = if fh == 0.0 || fw == 0.0 {
                (0.0, 0.0, sw, sh)
            } else if fw / fh > sw / sh {
                let h = sw / (fw / fh);
                (0.0, (sh - h) * 0.5, sw, h)
            } else {
                let w = sh * (fw / fh);
                ((sw - w) * 0.5, 0.0, w, sh)
            };

            let viewport = vk::Viewport {
                x: vx as f32,
                y: vy as f32,
                width: vw as f32,
                height: vh as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            };
            device.cmd_set_viewport(cmd, 0, std::slice::from_ref(&viewport));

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
            device.cmd_set_scissor(cmd, 0, std::slice::from_ref(&scissor));

            device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                state.blit.pipeline_layout,
                0,
                std::slice::from_ref(&state.descriptor_set),
                &[],
            );
            device.cmd_draw(cmd, 3, 1, 0, 0);
            device.cmd_end_rendering(cmd);

            // Hand the frame to the host's overlay, if any. It opens its own
            // dynamic-rendering pass with LOAD — see `crate::Overlay`. The
            // present call below stays ours, which is the whole point (0039).
            if let Some(overlay) = overlay {
                overlay.draw(
                    device,
                    cmd,
                    swapchain_view,
                    ctx.swapchain_extent,
                    ctx.swapchain_format,
                )?;
            }

            // Render cursor overlay on top (LOAD)
            if let Some((cursor_renderer, cursor_state)) = cursor {
                if cursor_state.visible {
                    let cursor_color_attachments = [vk::RenderingAttachmentInfo::default()
                        .image_view(swapchain_view)
                        .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                        .load_op(vk::AttachmentLoadOp::LOAD)
                        .store_op(vk::AttachmentStoreOp::STORE)];
                    let cursor_rendering_info = vk::RenderingInfo::default()
                        .render_area(vk::Rect2D {
                            offset: vk::Offset2D { x: 0, y: 0 },
                            extent: ctx.swapchain_extent,
                        })
                        .layer_count(1)
                        .color_attachments(&cursor_color_attachments);
                    device.cmd_begin_rendering(cmd, &cursor_rendering_info);
                    cursor_renderer.render(
                        device,
                        cmd,
                        cursor_state,
                        state.frame_width,
                        state.frame_height,
                        ctx.swapchain_extent.width,
                        ctx.swapchain_extent.height,
                        ctx.swapchain_format,
                    );
                    device.cmd_end_rendering(cmd);
                }
            }
        }
    }

    // Transition to present.
    //
    // `dstStageMask` is COLOR_ATTACHMENT_OUTPUT rather than BOTTOM_OF_PIPE
    // because that is the stage `render_finished` is signalled at, and the
    // present waits on that semaphore. A transition ending at BOTTOM_OF_PIPE is
    // not ordered before a signal at colour output, so the present could read
    // an image whose layout transition had not completed —
    // `SYNC-HAZARD-PRESENT-AFTER-WRITE`.
    {
        let barrier = vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .src_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .dst_access_mask(vk::AccessFlags2::NONE)
            .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
            .image(swapchain_image)
            .subresource_range(subresource_color());
        let dep =
            vk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&barrier));
        unsafe { device.cmd_pipeline_barrier2(cmd, &dep) };
    }

    end_command_buffer(device, cmd)?;

    let mut wait_sem_infos = vec![
        vk::SemaphoreSubmitInfo::default()
            .semaphore(sync.image_available)
            .stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT),
    ];
    // A PyroWave picture converted in this submit is only written once its
    // decode's point is reached. Waited at the compute stage, where it is read.
    if let Some((semaphore, value)) = state.pending_wait.take() {
        wait_sem_infos.push(
            vk::SemaphoreSubmitInfo::default()
                .semaphore(semaphore)
                .value(value)
                .stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER),
        );
    }
    let cmd_si = vk::CommandBufferSubmitInfo::default().command_buffer(cmd);
    // Two signals: the binary one the present waits on, and the timeline value
    // that says this frame's work is done. The timeline is signalled at
    // ALL_COMMANDS rather than at colour output, because it is what every
    // deferred destruction is waiting on and those resources include ones no
    // colour attachment ever touched.
    let this_frame = sync.submitted + 1;
    let render_finished = sync.render_finished[image_index as usize];
    let sig_sem_infos = [
        vk::SemaphoreSubmitInfo::default()
            .semaphore(render_finished)
            .stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT),
        vk::SemaphoreSubmitInfo::default()
            .semaphore(sync.timeline)
            .value(this_frame)
            .stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS),
    ];

    let submit_info = vk::SubmitInfo2::default()
        .wait_semaphore_infos(&wait_sem_infos)
        .command_buffer_infos(std::slice::from_ref(&cmd_si))
        .signal_semaphore_infos(&sig_sem_infos);

    {
        let _guard = ctx.queue_lock.lock();
        unsafe {
            device
                .queue_submit2(ctx.graphics_queue, &[submit_info], vk::Fence::null())
                .context("queue_submit2")?;
        }
    }
    // Only now, after a submit that cannot fail silently: a frame that returned
    // early above never gets here, which is what keeps the wait satisfied.
    sync.submitted = this_frame;

    // Label the present and ask for its timings, when the surface will report
    // them. Both structures are parallel arrays over the presented swapchains,
    // and there is exactly one here.
    let present_id = ctx
        .present_feedback
        .as_mut()
        .map(|f| f.reserve_present_id())
        .unwrap_or(0);
    let timing_infos = ctx
        .present_feedback
        .as_ref()
        .map(|f| [f.timing_info()])
        .unwrap_or_default();
    let present_ids = [present_id];

    let mut present_id2 = vk::PresentId2KHR::default().present_ids(&present_ids);
    let mut timings = vk::PresentTimingsInfoEXT::default().timing_infos(&timing_infos);

    let after_record = std::time::Instant::now();
    let mut present_info = vk::PresentInfoKHR::default()
        .wait_semaphores(std::slice::from_ref(&render_finished))
        .swapchains(std::slice::from_ref(&ctx.swapchain))
        .image_indices(std::slice::from_ref(&image_index));
    if present_id != 0 {
        present_info = present_info.push(&mut present_id2).push(&mut timings);
    }

    window.pre_present_notify();

    let present_result = {
        let _guard = ctx.queue_lock.lock();
        unsafe {
            ctx.swapchain_loader
                .queue_present(ctx.graphics_queue, &present_info)
        }
    };
    let after_present = std::time::Instant::now();

    let ms = |a: std::time::Instant, b: std::time::Instant| b.duration_since(a).as_secs_f64() * 1e3;
    state.phases = RenderPhases {
        wait_ms: ms(frame_start, after_wait),
        acquire_ms: ms(acquire_start, after_acquire),
        // From the image being in hand to the present call, which is the
        // recording and the submit and nothing that waits.
        record_ms: ms(after_acquire, after_record),
        present_ms: ms(after_record, after_present),
        gpu_ms: state.phases.gpu_ms,
    };

    // The GPU may still be executing this buffer. It goes on the queue against
    // the value this frame's submit will signal, regardless of how the present
    // went: the submit succeeded, so the buffer is in flight either way.
    state.deletes.free_command_buffer_after(this_frame, cmd);

    // Decoded pictures the frame sampled are released the same way. A picture
    // pins a DPB slot, and the slot cannot go back to the decoder until the
    // submit that read it has completed.
    for picture in state.retired_pictures.drain(..) {
        state.deletes.retire_picture_after(this_frame, picture);
    }
    for frame in state.retired_dma.drain(..) {
        state.deletes.retire_dma_buf_after(this_frame, frame);
    }

    // Drain whatever the driver has for us, whether or not this present went
    // through. A timing queue nobody reads fills up, and a driver whose queue is
    // full starts failing presents — which is how a transient error becomes a
    // permanent one.
    poll_present_timing(ctx);

    match present_result {
        Ok(false) => Ok(true),
        // A suboptimal or out-of-date swapchain is what a window move or resize
        // looks like from here. It is routine, and the answer is to rebuild the
        // swapchain — not to fail the frame. Propagating it instead left the
        // image acquired but never presented and `render_finished` signalled with
        // nobody to wait on it; after a few the swapchain runs out of images and
        // every acquire blocks for its full timeout, which is what made the
        // window stop responding.
        Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) | Err(vk::Result::SUBOPTIMAL_KHR) => {
            if let Err(e) = ctx.recreate_swapchain(window) {
                tracing::error!("swapchain recreate after present: {e}");
            }
            // Rebuild the per-image semaphores for the new images. Safe here
            // because `recreate_swapchain` waited for device idle, so no
            // present is still holding one.
            sync.resize_for_swapchain(&ctx.device, ctx.swapchain_images.len());
            window.request_redraw();
            // The image was presented; the swapchain going stale afterwards does
            // not un-present it.
            Ok(true)
        }
        // The present did not happen: the driver's queue of past timing results
        // is full and it refuses to label another one. The image is still
        // acquired and `render_finished` is still signalled with nobody left to
        // wait on it, so this has to be recovered exactly like the stale
        // swapchain above — propagating it leaked one swapchain image per
        // occurrence, and once every image had leaked, every later acquire timed
        // out and the window showed the black it was cleared to and nothing
        // else. Four presents were enough.
        Err(vk::Result::ERROR_PRESENT_TIMING_QUEUE_FULL_EXT) => {
            ctx.present_timing_full_count += 1;
            // Rebuilding the swapchain is what releases the acquired image, and
            // it drops the feedback object with it.
            let retire = ctx.present_timing_full_count >= PRESENT_TIMING_FULL_LIMIT;
            if retire && !ctx.present_timing_retired {
                tracing::warn!(
                    "present timing queue full on {} presents; retiring present timing for this \
                     session — frame pacing loses its vblank phase, the picture does not",
                    ctx.present_timing_full_count,
                );
                ctx.present_timing_retired = true;
            }
            if let Err(e) = ctx.recreate_swapchain(window) {
                tracing::error!("swapchain recreate after timing-queue-full present: {e:#}");
            }
            sync.resize_for_swapchain(&ctx.device, ctx.swapchain_images.len());
            window.request_redraw();
            // Nothing reached the screen, so this frame is not a presented one.
            Ok(false)
        }
        Err(e) => Err(e).context("queue_present"),
    }
}

// ── Reconstructor: decode -> reconstruction -> present, as one object ─────
//
// 0039's boundary. It owns the swapchain and makes the present call; the host
// supplies a surface and, optionally, an overlay.

pub struct Reconstructor {
    pub window: Arc<dyn crate::PresentSurface>,
    pub ctx: VkCtx,
    pub frame_sync: FrameSync,
    pub render_state: RenderState,
    pub postprocess: super::postprocess::PostProcessChain,
    pub cursor_renderer: super::cursor::CursorRenderer,
    pub cursor_state: Arc<Mutex<CursorState>>,
    /// Frames that reached the screen this render cycle. Zero on a cycle that
    /// bailed out before presenting, even if a frame was taken from the channel
    /// — see `pending_frames`.
    pub frames_drained: usize,
    /// Frames taken from the decode channel that have not been presented yet.
    ///
    /// A redraw can consume a frame and then fail to present it: the swapchain
    /// goes out of date on a window move, or the previous frame's fence has not
    /// signalled. The frame is not lost — it stays in `render_state` and goes out
    /// on the next cycle — but counting it as presented shifted every later
    /// frame's dump ordinal by one, and the contiguity check could not see it
    /// because the ordinals were still contiguous. Measured: our frame 10 was
    /// the stream's frame 9.
    pending_frames: usize,
}

impl Reconstructor {
    pub fn new(
        window: Arc<dyn crate::PresentSurface>,
        cursor_state: Arc<Mutex<CursorState>>,
    ) -> Result<Self> {
        let ctx = VkCtx::new(window.clone())?;
        let frame_sync = FrameSync::new(&ctx.device, ctx.swapchain_images.len())?;
        let render_state = RenderState::new(&ctx)?;
        let cursor_renderer = super::cursor::CursorRenderer::new(&ctx)?;

        let mut postprocess = super::postprocess::PostProcessChain::new();
        postprocess.register(Box::new(super::passes::deblock::DeblockFactory));
        postprocess.register(Box::new(super::passes::deband::DebandFactory));
        postprocess.register(Box::new(super::passes::cas::CASFactory));
        postprocess.register(Box::new(super::passes::easu::EASUFactory));
        postprocess.add_pass(super::passes::PassType::Deblock);
        postprocess.add_pass(super::passes::PassType::Deband);
        postprocess.add_pass(super::passes::PassType::EASU);
        postprocess.add_pass(super::passes::PassType::CAS);

        Ok(Self {
            window,
            ctx,
            frame_sync,
            render_state,
            postprocess,
            cursor_renderer,
            cursor_state,
            frames_drained: 0,
            pending_frames: 0,
        })
    }

    /// Set which matrix takes the stream's YUV samples to RGB.
    ///
    /// Defaults to BT.709, so this only needs calling for an HDR stream.
    ///
    /// Recreates the swapchain when the presentation engine would otherwise be
    /// reading the values the wrong way: the matrix is the shader's business,
    /// but the transfer function that comes with it is the swapchain colour
    /// space's, and that is fixed when the swapchain is created.
    pub fn set_colour_space(&mut self, colour_space: crate::ColourSpace) {
        self.render_state
            .yuv_converter
            .set_colour_space(colour_space);
        if self.ctx.set_content_colour_space(colour_space) {
            let window = self.window.clone();
            if let Err(e) = self.ctx.recreate_swapchain(&*window) {
                // Not fatal: the old swapchain is gone either way, and the
                // next resize or present failure recreates it. Said out loud
                // because until then the picture is presented as SDR.
                tracing::warn!("could not recreate the swapchain for {colour_space:?}: {e}");
            } else {
                tracing::info!(
                    "presenting {:?} through {:?}",
                    self.ctx.swapchain_format,
                    self.ctx.swapchain_colour_space
                );
            }
        }
    }

    /// The brightest pixel this stream has carried, in nits, or `None` when
    /// it is not a PQ stream or nothing has been converted yet.
    ///
    /// Measured by the converter as it runs; see
    /// [`super::yuv_convert::YuvConverter::peak_signal`]. Only meaningful for
    /// PQ, whose signal values are absolute luminance -- an SDR stream's are
    /// relative to a white the display chooses, so there is no nit figure to
    /// report.
    pub fn measured_peak_nits(&self) -> Option<f32> {
        let (space, ..) = self.render_state.yuv_converter.applied();
        if space != crate::ColourSpace::Hdr2100Pq {
            return None;
        }
        self.render_state
            .yuv_converter
            .peak_signal()
            .map(super::readback::pq_to_nits)
            .filter(|nits| *nits <= super::PLAUSIBLE_PEAK_NITS)
    }

    /// Tell the compositor how bright this stream's picture goes.
    ///
    /// See [`super::VkCtx::set_hdr_metadata`]. Here so a host that has a
    /// renderer does not also need the context.
    pub fn set_hdr_metadata(&mut self, metadata: crate::HdrMetadata) {
        self.ctx.set_hdr_metadata(metadata);
    }

    /// Read the converted frame back and say where its values sit.
    ///
    /// The picture the swapchain receives is PQ, and PQ code values decode to
    /// absolute luminance, so this turns "the blacks look grey" into a number
    /// of nits that is either in the stream or is not. Anything the chain does
    /// after the conversion -- the post passes, the cursor, the overlay -- is
    /// deliberately excluded: this says what arrived, so that what the rest of
    /// the chain and the display do to it can be told apart from it.
    ///
    /// Waits for the device to go idle and copies with its own submit, so it is
    /// a diagnostic and never a frame's business. Returns `None` when nothing
    /// has been converted yet.
    pub fn probe_signal(&self) -> Option<super::readback::SignalStats> {
        let state = &self.render_state;
        if !state.on_rgba_path {
            return None;
        }
        let (image, width, height) = state.rgba_target.map(|(i, _, _, w, h)| (i, w, h))?;
        let raw = super::readback::read_image_raw(
            &self.ctx,
            image,
            width,
            height,
            super::passes::PASS_FORMAT,
        )
        .inspect_err(|e| tracing::warn!("signal probe: {e}"))
        .ok()?;
        super::readback::signal_stats(&raw)
    }

    /// How the last frame's samples were read: matrix, range, whether the
    /// range was read from the stream or assumed, and the sample layout.
    pub fn colour_applied(
        &self,
    ) -> (
        crate::ColourSpace,
        crate::ColourRange,
        bool,
        crate::SampleLayout,
    ) {
        self.render_state.yuv_converter.applied()
    }

    /// Set the range the stream quantised its samples to.
    ///
    /// Read from the bitstream, not chosen: see [`crate::ColourRange`].
    pub fn set_colour_range(&mut self, range: crate::ColourRange) {
        self.render_state.yuv_converter.set_range(range);
    }

    /// Point the deblock pass at the block grid this codec actually uses.
    ///
    /// The grid is not the same across codecs — see
    /// [`passes::deblock::block_grid_for`] — and getting it wrong makes the
    /// filter both miss real boundaries and touch pixels that cannot carry one.
    /// Safe to call on every frame; it only marks the pass dirty on a change.
    pub fn set_codec(&mut self, codec: crate::VideoCodec) {
        let grid = super::passes::deblock::block_grid_for(codec);
        self.postprocess
            .set_suppressed(super::passes::PassType::Deblock, grid.is_none());
        let Some((min, max)) = grid else {
            return;
        };
        let deblocks: Vec<usize> = self
            .postprocess
            .configs()
            .iter()
            .enumerate()
            .filter(|(_, cfg)| cfg.pass_type == super::passes::PassType::Deblock)
            .map(|(i, _)| i)
            .collect();
        for i in deblocks {
            self.postprocess.set_param(i, "gridMin", min);
            self.postprocess.set_param(i, "gridMax", max);
        }
    }

    pub fn resize(&mut self) {
        if let Err(e) = self.ctx.recreate_swapchain(&self.window) {
            tracing::error!("swapchain recreate on resize: {e}");
        }
        // The image count can change with the swapchain, and `render_finished`
        // is one semaphore per image.
        self.frame_sync
            .resize_for_swapchain(&self.ctx.device, self.ctx.swapchain_images.len());
    }

    /// Handles for the video decoder to share this renderer's Vulkan device, so
    /// decoded images are usable here directly. `None` when the device cannot
    /// decode (the decoder then falls back to VA-API).
    pub fn shared_decode_device(&self) -> Option<crate::decode::video::SharedVulkanDevice> {
        if !self.ctx.decode_capable && self.ctx.pyro_queue.is_none() {
            return None;
        }
        Some(crate::decode::video::SharedVulkanDevice {
            entry: self.ctx.entry.clone(),
            instance: self.ctx.instance.clone(),
            physical_device: self.ctx.pdevice,
            device: self.ctx.device.clone(),
            graphics_family: self.ctx.graphics_family,
            unified_image_layouts: self.ctx.unified_image_layouts,
            pyro_queue: self.ctx.pyro_queue,
            queue_lock: self.ctx.queue_lock.clone(),
            video_decode: self.ctx.decode_capable,
        })
    }

    /// Give back every decoded picture still held, so the decoder can be
    /// dropped safely.
    ///
    /// A picture borrows a decoder-owned image, so dropping the decoder while
    /// one is alive invalidates it — pixelforge warns about exactly this. The
    /// order teardown needs is therefore the opposite of the one struct fields
    /// drop in: pictures back first, decoder second, device last.
    ///
    /// Waits for the device before releasing, because the last submitted frame
    /// may still be sampling the picture it holds.
    pub fn release_decoded_pictures(&mut self) {
        self.ctx.wait_idle().ok();
        let state = &mut self.render_state;
        state.retire_held();
        state.on_rgba_path = false;
        state.retired_pictures.clear();
        for frame in state.retired_dma.drain(..) {
            frame.destroy(&self.ctx.device);
        }
        // The device is idle, so whatever the queue is still holding against a
        // timeline value it has not observed is finished with regardless.
        self.render_state
            .deletes
            .drain_all(&self.ctx.device, self.ctx.command_pool);
    }

    /// The display's refresh period, if the driver reports one, and how long
    /// ago the last frame we presented actually reached the screen.
    ///
    /// Both come from `VK_EXT_present_timing`, so both are `None` on a surface
    /// that cannot report it. The scanout time is a real photon time in the
    /// same domain as GPU timestamps — not the moment we happened to ask.
    pub fn present_timing(&self) -> (Option<std::time::Duration>, Option<f64>) {
        let interval = self.ctx.vblank.interval();
        let since = self.ctx.vblank.last_displayed().map(|displayed| {
            crate::vulkan::device_clock::HostInstant::now().duration_since(displayed) as f64 / 1.0e6
        });
        (interval, since)
    }

    /// Whether frames are being paced onto the refresh, and the present mode
    /// that decided it.
    pub fn pacing(&self) -> (bool, &'static str) {
        match self.ctx.present_mode {
            ash::vk::PresentModeKHR::FIFO => (true, "FIFO"),
            ash::vk::PresentModeKHR::FIFO_RELAXED => (true, "FIFO relaxed"),
            ash::vk::PresentModeKHR::MAILBOX => (false, "MAILBOX"),
            ash::vk::PresentModeKHR::IMMEDIATE => (false, "IMMEDIATE"),
            other => {
                let _ = other;
                (false, "other")
            }
        }
    }

    /// Where the last frame's time went, split into waiting and working.
    pub fn render_phases(&self) -> RenderPhases {
        self.render_state.phases
    }

    /// When to start a frame's work, so it finishes just before a refresh.
    ///
    /// Groundwork, and nothing calls it. Kept because the hard parts are done
    /// and measured -- the grid, the phase, the staleness bound -- and the
    /// next thing that needs to put a frame on the screen at a chosen moment
    /// rather than as soon as possible, generated frames among them, needs
    /// exactly this. What it does not need is the hold that used to sit on
    /// top of it.
    ///
    /// `None` means draw now -- either there is no grid to pace against, or
    /// pacing this swapchain would make things worse.
    ///
    /// It only helps under FIFO. There, a present that misses a refresh waits
    /// for the whole of the next one, so starting the work to land on the
    /// boundary is free latency. Under MAILBOX the compositor already takes
    /// the newest image at each refresh, which absorbs arrival jitter by
    /// itself -- holding a frame in front of that is a second grid in series
    /// with the first, and the two beat against each other.
    ///
    /// Measured on a 120 Hz MAILBOX swapchain carrying a 60 frame stream:
    /// pacing held every frame a median 4.4 ms, moved the frame-to-frame
    /// interval from 16.71 ms to 17.41 ms, and widened its 95th percentile
    /// from 17.9 ms to 19.2 ms. The hold is not a tuning error -- work was
    /// 0.7 ms, so even a perfect reservation leaves half an interval of
    /// quantising.
    ///
    /// Under FIFO it measured the same as MAILBOX did -- 17.28 ms against
    /// 17.41 -- and still overshot its own boundary into a third refresh in
    /// six of fifteen seconds, in the mode whose whole argument is that
    /// missing one is expensive. The reservation was not the problem: a
    /// release computed here, handed to a timer, and woken through an event
    /// loop arrives with more jitter than the slack it was given. Pacing from
    /// this loop needs a precise wait, and this loop carries input, so a
    /// precise wait here costs keystrokes. That is the thing to solve before
    /// trying again.
    ///
    /// `NESTRI_PRESENT_MODE=fifo` is how to try it.
    pub fn release_for(&self, need: std::time::Duration) -> Option<std::time::Instant> {
        if !matches!(
            self.ctx.present_mode,
            ash::vk::PresentModeKHR::FIFO | ash::vk::PresentModeKHR::FIFO_RELAXED
        ) {
            return None;
        }
        let now = crate::vulkan::device_clock::HostInstant::now();
        let release = self.ctx.vblank.release_for(now, need)?;
        let wait = release.duration_since(now);
        if wait <= 0 {
            return None;
        }
        Some(std::time::Instant::now() + std::time::Duration::from_nanos(wait as u64))
    }

    /// Dimensions of the decoder output — the internal resolution the
    /// reconstruction is working from.
    pub fn decoded_dims(&self) -> (u32, u32) {
        (
            self.render_state.frame_width,
            self.render_state.frame_height,
        )
    }

    /// The physical device's reported name, for a run's provenance. 0038's cost
    /// term is a property of (GPU, driver, parameters), so a measurement that
    /// does not say which GPU it was taken on is not a measurement.
    pub fn gpu_name(&self) -> Option<String> {
        let props = unsafe {
            self.ctx
                .instance
                .get_physical_device_properties(self.ctx.pdevice)
        };
        props
            .device_name_as_c_str()
            .ok()
            .map(|c| c.to_string_lossy().into_owned())
    }

    /// Driver name and version as the driver itself reports them. The same GPU
    /// on two Mesa versions is two different cost measurements.
    pub fn driver_name(&self) -> Option<String> {
        let mut driver = vk::PhysicalDeviceDriverProperties::default();
        let mut props2 = unsafe { vk::PhysicalDeviceProperties2::default().extend(&mut driver) };
        unsafe {
            self.ctx
                .instance
                .get_physical_device_properties2(self.ctx.pdevice, &mut props2)
        };
        let name = driver
            .driver_name_as_c_str()
            .ok()?
            .to_string_lossy()
            .into_owned();
        let info = driver
            .driver_info_as_c_str()
            .ok()
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_default();
        Some(if info.is_empty() {
            name
        } else {
            format!("{name} ({info})")
        })
    }

    /// Read back the image the reconstruction chain last wrote, before the
    /// blit to the swapchain — so no cursor and no overlay is in it.
    ///
    /// `None` when the chain produced nothing this run (disabled, or no frame
    /// has arrived yet). Slow by construction; see `vulkan::readback`.
    pub fn readback_output(&self) -> Result<Option<super::readback::FrameDump>> {
        let Some((image, w, h, fmt)) = self.postprocess.output_target() else {
            return Ok(None);
        };
        super::readback::read_image_rgba(&self.ctx, image, w, h, fmt).map(Some)
    }

    /// Per-pass GPU time for the passes that are currently built, in config
    /// order, paired with the pass label. Passes that are configured but
    /// disabled do not appear.
    pub fn pass_latencies_ns(&self) -> Vec<(&'static str, u64)> {
        self.postprocess
            .configs()
            .iter()
            .enumerate()
            .filter_map(|(i, cfg)| {
                self.postprocess
                    .pass_latency_for_config(i)
                    .map(|ns| (cfg.pass_type.label(), ns))
            })
            .collect()
    }

    pub fn render(
        &mut self,
        video_decode_handle: &mut crate::decode::VideoDecodeHandle,
        overlay: Option<&mut dyn crate::Overlay>,
    ) -> Result<()> {
        self.render_from(Some(video_decode_handle), overlay)
    }

    /// Present with no stream behind it: the last picture if one is still
    /// held, the black placeholder otherwise, with the overlay over it.
    ///
    /// For an app that shows its own screens before a session or between two
    /// -- a list of hosts, a menu -- in the same window the stream will use.
    pub fn render_idle(&mut self, overlay: Option<&mut dyn crate::Overlay>) -> Result<()> {
        self.render_from(None, overlay)
    }

    fn render_from(
        &mut self,
        video_decode_handle: Option<&mut crate::decode::VideoDecodeHandle>,
        mut overlay: Option<&mut dyn crate::Overlay>,
    ) -> Result<()> {
        let Self {
            ctx,
            frame_sync,
            render_state,
            postprocess,
            cursor_renderer,
            cursor_state,
            window,
            ..
        } = self;

        // Any host-side upload the overlay needs (egui font atlases) happens
        // before we take mutable borrows for the frame.
        if let Some(o) = overlay.as_deref_mut() {
            o.prepare(ctx)?;
        }

        // Take the newest decoded frame, if any (newest-wins hand-off).
        if let Some(frame) = video_decode_handle.and_then(|h| h.frame_rx.take()) {
            render_state.import_frame(ctx, frame)?;
            self.pending_frames += 1;
        }

        // Snap cursor state and update texture if needed
        let cursor_snapshot = cursor_state.blocking_lock().clone();
        if let Some(image) = &cursor_snapshot.image {
            cursor_renderer.update_cursor_texture(ctx, image);
        }

        let cursor_ref = Some((&*cursor_renderer, &cursor_snapshot));

        let presented = render_frame(
            ctx,
            frame_sync,
            render_state,
            Some(postprocess),
            overlay,
            cursor_ref,
            window,
        )?;

        self.frames_drained = if presented {
            std::mem::take(&mut self.pending_frames)
        } else {
            0
        };
        Ok(())
    }
}
