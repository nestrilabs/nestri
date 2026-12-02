use std::ffi::CStr;
use std::sync::Arc;

use anyhow::{Context, Result};
use ash::vk;
use ash::vk::Handle as _;
use ash::vk::TaggedStructure;
use pf_ash::vk::Handle as _;
use raw_window_handle::{HasDisplayHandle, RawDisplayHandle, RawWindowHandle};

pub struct SurfaceFactory {
    surface_loader: ash::khr::surface::Instance,
    display_handle: raw_window_handle::RawDisplayHandle,
    pub surface: Option<vk::SurfaceKHR>,
}
impl SurfaceFactory {
    pub fn new(
        entry: &ash::Entry,
        instance: &ash::Instance,
        display_handle: raw_window_handle::RawDisplayHandle,
    ) -> Self {
        let surface_loader = ash::khr::surface::Instance::load(entry, instance);
        Self {
            surface_loader,
            display_handle,
            surface: None,
        }
    }

    pub fn create_surface(
        &mut self,
        entry: &ash::Entry,
        instance: &ash::Instance,
        window: &dyn crate::PresentSurface,
    ) -> Result<vk::SurfaceKHR> {
        if let Some(old) = self.surface.take() {
            unsafe {
                self.surface_loader.destroy_surface(old, None);
            }
        }
        let wh = window.window_handle().unwrap().as_raw();

        let s = unsafe { create_raw_surface(entry, instance, self.display_handle, wh)? };
        self.surface = Some(s);
        Ok(s)
    }
}

/// Ask pixelforge what the caller's device must provide, from the caller's
/// handles. pixelforge uses its own ash snapshot, so the handles are wrapped
/// once here rather than converting every field of the answer.
fn pf_device_requirements(
    builder: &pixelforge::vulkan::VideoContextBuilder,
    entry: &ash::Entry,
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Result<pixelforge::vulkan::DeviceRequirements> {
    let pf_entry = unsafe { pf_ash::Entry::load()? };
    let pf_instance = unsafe {
        pf_ash::Instance::load(
            pf_entry.static_fn(),
            pf_ash::vk::Instance::from_raw(instance.handle().as_raw()),
        )
    };
    let pf_pd = unsafe { pf_ash::vk::PhysicalDevice::from_raw(physical_device.as_raw()) };
    builder
        .device_requirements(&pf_entry, &pf_instance, pf_pd)
        .map_err(Into::into)
}

/// The instance extensions a surface on this display needs.
fn required_surface_extensions(display: RawDisplayHandle) -> Result<Vec<&'static std::ffi::CStr>> {
    use raw_window_handle::RawDisplayHandle as D;
    Ok(match display {
        D::Wayland(_) => vec![ash::khr::wayland_surface::NAME],
        D::Xlib(_) => vec![ash::khr::xlib_surface::NAME],
        D::Xcb(_) => vec![ash::khr::xcb_surface::NAME],
        D::Windows(_) => vec![ash::khr::win32_surface::NAME],
        d => anyhow::bail!("no Vulkan surface extensions for display {d:?}"),
    })
}

/// Create a surface from the handles winit gave us.
///
/// This used to be `ash-window`, which is tied to the crates.io `ash`. The
/// client now uses `pixelforge-ash` so its device and queue handles are the
/// same types pixelforge takes, and a second binding crate would make every
/// call across that boundary a type error. The surface is the one place the
/// window system was hiding, so it is written out here.
unsafe fn create_raw_surface(
    entry: &ash::Entry,
    instance: &ash::Instance,
    display: RawDisplayHandle,
    window: RawWindowHandle,
) -> Result<vk::SurfaceKHR> {
    use raw_window_handle::{RawDisplayHandle as D, RawWindowHandle as W};

    let result = match (display, window) {
        (D::Wayland(d), W::Wayland(w)) => {
            let loader = ash::khr::wayland_surface::Instance::load(entry, instance);
            let info = vk::WaylandSurfaceCreateInfoKHR::default()
                .display(d.display.as_ptr())
                .surface(w.surface.as_ptr());
            unsafe { loader.create_wayland_surface(&info, None) }
        }
        (D::Xlib(d), W::Xlib(w)) => {
            let loader = ash::khr::xlib_surface::Instance::load(entry, instance);
            let info = vk::XlibSurfaceCreateInfoKHR::default()
                .dpy(
                    d.display
                        .map(|p| p.as_ptr())
                        .unwrap_or(std::ptr::null_mut()),
                )
                .window(w.window);
            unsafe { loader.create_xlib_surface(&info, None) }
        }
        (D::Xcb(d), W::Xcb(w)) => {
            let loader = ash::khr::xcb_surface::Instance::load(entry, instance);
            let info = vk::XcbSurfaceCreateInfoKHR::default()
                .connection(
                    d.connection
                        .map(|p| p.as_ptr())
                        .unwrap_or(std::ptr::null_mut()),
                )
                .window(w.window.get());
            unsafe { loader.create_xcb_surface(&info, None) }
        }
        (D::Windows(_), W::Win32(w)) => {
            let loader = ash::khr::win32_surface::Instance::load(entry, instance);
            let info = vk::Win32SurfaceCreateInfoKHR::default()
                .hwnd(w.hwnd.get())
                .hinstance(w.hinstance.map(|h| h.get()).unwrap_or(0));
            unsafe { loader.create_win32_surface(&info, None) }
        }
        (d, w) => anyhow::bail!("no Vulkan surface for display {d:?} and window {w:?}"),
    };

    result.map_err(Into::into)
}
impl Drop for SurfaceFactory {
    fn drop(&mut self) {
        if let Some(s) = self.surface.take() {
            unsafe {
                self.surface_loader.destroy_surface(s, None);
            }
        }
    }
}

pub mod blit;
pub(crate) mod blue_noise;
pub mod cursor;
pub mod device_clock;
pub mod dmabuf;
pub(crate) mod half_float;
pub mod passes;
pub mod postprocess;
pub mod present_feedback;
pub mod readback;
#[cfg(target_os = "linux")]
mod render_node;
pub mod renderer;
pub mod shaders;
pub mod timestamp_pool;
pub mod yuv_convert;

/// The brightest a measured peak can be and still be a measurement.
///
/// PQ can encode ten thousand nits, but no mastering display ever built goes
/// past four thousand, so content does not contain more. A reading above this
/// is not bright content, it is content from somewhere else: an sRGB frame
/// converted as though it were PQ puts white at 1.0, and 1.0 in PQ is the full
/// ten thousand.
///
/// That happens for real, in the window between a game leaving HDR and the
/// host's word for it arriving. The declaration is what tells this client
/// which curve to read, and it travels beside the frames rather than in them,
/// so for a moment the frames are sRGB and the curve is still PQ. The window
/// is small and the measurement is monotonic, which is the bad combination:
/// one poisoned frame would pin the peak at ten thousand nits until the stream
/// changed again.
///
/// Reading the colour space out of the bitstream would close it properly,
/// since that cannot arrive out of order with the frames it describes. Until
/// then this bounds the damage to nothing.
pub(crate) const PLAUSIBLE_PEAK_NITS: f32 = 4000.0;

pub struct VkCtx {
    /// The Vulkan entry, retained so the video decoder can adopt this device
    /// (pixelforge's `build_from_existing_decode` needs it).
    pub entry: ash::Entry,
    pub instance: ash::Instance,
    pub surface_factory: SurfaceFactory,
    pub surface: vk::SurfaceKHR,
    pub surface_loader: ash::khr::surface::Instance,
    pub pdevice: vk::PhysicalDevice,
    pub device: ash::Device,
    /// Whether `pdevice`/`device` support hardware video decode (pixelforge).
    /// When true the decoder can share this device instead of creating its own.
    pub decode_capable: bool,
    /// Whether `VK_KHR_unified_image_layouts` was enabled on `device`, with both
    /// `unifiedImageLayouts` and `unifiedImageLayoutsVideo`.
    ///
    /// pixelforge cannot ask the device what it was created with, so the decoder
    /// has to be told: with the promise it hands over its own DPB images in
    /// `GENERAL`, without it every decoded picture is first copied into a
    /// private image.
    pub unified_image_layouts: bool,
    /// Whether `VK_EXT_image_drm_format_modifier` was enabled on `device`.
    ///
    /// Decides how a VA-API picture is imported: with it, each plane is an
    /// image declaring the layout the decoder wrote; without it -- RADV before
    /// GFX9 -- the bytes can only be read as linear and are copied out.
    pub drm_format_modifier: bool,
    /// The queue nespyro decodes on, when the device was created for it. See
    /// [`pyro_queue`].
    pub pyro_queue: Option<(u32, u32)>,
    /// Held around every submit and present on `graphics_queue`, and around
    /// every `vkDeviceWaitIdle`, when PyroWave shares that queue with the render
    /// thread. A no-op lock otherwise.
    ///
    /// A `VkQueue` may not be used from two threads at once, and a device with
    /// a single queue -- Intel's, under ANV -- leaves nespyro nowhere else to
    /// submit. `vkDeviceWaitIdle` counts as using every queue.
    pub queue_lock: nespyro::QueueLock,
    pub graphics_queue: vk::Queue,
    pub compute_queue: vk::Queue,
    pub graphics_family: u32,
    pub compute_family: u32,
    pub command_pool: vk::CommandPool,
    pub swapchain_loader: ash::khr::swapchain::Device,
    pub swapchain: vk::SwapchainKHR,
    pub swapchain_format: vk::Format,
    /// How the swapchain hands frames over, which decides whether pacing them
    /// is worth anything: see .
    pub present_mode: vk::PresentModeKHR,
    /// What the presentation engine will do with the values written to the
    /// swapchain. Tracked because it is not a free choice: it follows
    /// `content_colour_space` and what the surface offers.
    pub swapchain_colour_space: vk::ColorSpaceKHR,
    /// How to tell the compositor how bright the stream is, when the device
    /// offers a way. `None` where it does not; see [`VkCtx::set_hdr_metadata`].
    hdr_metadata: Option<ash::ext::hdr_metadata::Device>,
    /// The last metadata set, so a swapchain rebuilt for any other reason
    /// keeps it. Metadata is swapchain state and does not survive one.
    content_metadata: Option<crate::HdrMetadata>,
    /// What the stream carries, which decides the pair above.
    content_colour_space: crate::ColourSpace,
    pub swapchain_extent: vk::Extent2D,
    pub swapchain_images: Vec<vk::Image>,
    pub swapchain_views: Vec<vk::ImageView>,
    pub descriptor_pool: vk::DescriptorPool,
    /// Correlates GPU timestamps with the host clock. `None` when the device
    /// cannot calibrate, which every reader must handle rather than unwrap.
    pub device_clock: Option<device_clock::DeviceClock>,
    /// Whether the device was created with the present-timing extensions.
    pub present_timing: bool,
    /// What the *surface* will report, which is a stricter question than what
    /// the device supports — see `SurfaceFeedbackSupport`.
    pub surface_feedback: present_feedback::SurfaceFeedbackSupport,
    /// Per-swapchain timing feedback, rebuilt whenever the swapchain is.
    pub present_feedback: Option<present_feedback::PresentTimingFeedback>,
    /// Refresh period and phase, fed from that feedback.
    pub vblank: present_feedback::VblankModel,
    /// Presents refused with `ERROR_PRESENT_TIMING_QUEUE_FULL_EXT` this session.
    ///
    /// Counted on the context rather than on the feedback object because the
    /// remedy for such a present is to rebuild the swapchain, and that builds a
    /// fresh feedback object with a fresh failure count. A tally that resets
    /// every time it is consulted never reaches its limit, so a driver whose
    /// timing queue is permanently full would refuse every present forever.
    ///
    /// A running total rather than a streak, for the same reason one step down:
    /// the recovery makes the next present succeed, so these failures alternate
    /// with successes and are never consecutive.
    pub present_timing_full_count: u32,
    /// Set once the streak above runs out of patience. Sticky for the life of
    /// the context, and checked when feedback is built, so the retirement
    /// survives the swapchain rebuilds that would otherwise undo it.
    pub present_timing_retired: bool,
}
impl VkCtx {
    pub fn new(window: Arc<dyn crate::PresentSurface>) -> Result<Self> {
        tracing::debug!("vulkan: creating instance");
        // The loader is opened at run time rather than linked, so a missing one
        // is an error here instead of a binary that will not start.
        let entry = unsafe { ash::Entry::load() }
            .context("loading the Vulkan loader — is one installed?")?;
        let instance = Self::create_instance(&entry, &window)?;

        let dh = window.display_handle()?.as_raw();
        let mut surface_factory = SurfaceFactory::new(&entry, &instance, dh);
        let surface = surface_factory.create_surface(&entry, &instance, &window)?;
        let surface_loader = ash::khr::surface::Instance::load(&entry, &instance);

        let (pdevice, graphics_family, compute_family) =
            Self::pick_physical_device(&entry, &instance, &surface_loader, surface)?;

        // Probe every codec pixelforge can decode. A device that handles H.264
        // is not guaranteed to handle H.265 or AV1, so one successful query is
        // not evidence for the others.
        let mut decode_codecs = Vec::new();
        let mut decode_builder = pixelforge::vulkan::VideoContextBuilder::new();
        for (codec, pf_codec) in [
            (
                crate::decode::video::VideoCodec::H264,
                pixelforge::Codec::H264,
            ),
            (
                crate::decode::video::VideoCodec::H265,
                pixelforge::Codec::H265,
            ),
            (
                crate::decode::video::VideoCodec::AV1,
                pixelforge::Codec::AV1,
            ),
        ] {
            let probe = pixelforge::vulkan::VideoContextBuilder::new().require_decode(pf_codec);
            if pf_device_requirements(&probe, &entry, &instance, pdevice).is_ok() {
                decode_codecs.push(codec);
                decode_builder = decode_builder.require_decode(pf_codec);
            }
        }
        let decode_reqs = if decode_codecs.is_empty() {
            None
        } else {
            pf_device_requirements(&decode_builder, &entry, &instance, pdevice).ok()
        };
        let decode_capable = decode_reqs.is_some();
        let unified_image_layouts = decode_reqs
            .as_ref()
            .is_some_and(|reqs| reqs.unified_image_layouts);
        if decode_capable {
            tracing::info!(
                "vulkan: physical device decodes {:?}; sharing device",
                decode_codecs
            );
            if unified_image_layouts {
                tracing::info!(
                    "vulkan: unified image layouts available; decoded frames need no copy"
                );
            } else {
                tracing::info!(
                    "vulkan: no unified image layouts; decoded frames will be copied out"
                );
            }
        } else {
            tracing::info!("vulkan: physical device has no video decode; decoder will fall back");
        }

        // PyroWave, independently: it needs compute and nothing from Vulkan
        // Video, so a device without a video decoder can still run it.
        let families = unsafe { instance.get_physical_device_queue_family_properties(pdevice) };
        let pyro =
            match nespyro::DeviceRequirements::query(&instance, pdevice, nespyro::Roles::DECODE) {
                Ok(reqs) => Some((reqs, pyro_queue(&families, graphics_family, compute_family))),
                Err(e) => {
                    tracing::info!("vulkan: PyroWave cannot be decoded here ({e})");
                    None
                }
            };
        let pyro_queue = pyro.as_ref().map(|(_, q)| *q);
        let queue_lock = if pyro_queue == Some((graphics_family, 0)) {
            tracing::info!(
                "vulkan: PyroWave shares the render queue, the device's only one; \
                 submissions to it are locked"
            );
            nespyro::QueueLock::shared()
        } else {
            nespyro::QueueLock::none()
        };
        crate::decode::video::set_pyrowave_capable(pyro.is_some());
        let claimed: &[crate::decode::video::VideoCodec] =
            if decode_capable { &decode_codecs } else { &[] };
        crate::decode::video::set_vulkan_decode_capable(claimed);

        let (device, calibrated_timestamps, present_timing, hdr_metadata, drm_format_modifier) =
            Self::create_device(
                &instance,
                pdevice,
                graphics_family,
                compute_family,
                decode_reqs.as_ref(),
                pyro.as_ref(),
            )?;
        let (graphics_queue, compute_queue) =
            Self::get_queues(&device, graphics_family, compute_family);

        let device_clock =
            device_clock::DeviceClock::new(&instance, &device, pdevice, calibrated_timestamps);
        if device_clock.is_some() {
            tracing::debug!("vulkan: GPU timestamps are on the host clock");
        }

        let surface_feedback = present_feedback::SurfaceFeedbackSupport::query(
            &entry,
            &instance,
            pdevice,
            surface,
            present_timing,
        );
        if !surface_feedback.present_timing {
            // Which gate failed matters: a device that lacks the extensions is a
            // different problem from a device that has them meeting a surface
            // that will not report. Saying only "unsupported" sends the reader
            // to the wrong one.
            if !present_timing {
                tracing::info!(
                    "no present timing: the device does not offer {} and {}, so a \
                     frame's arrival on the display cannot be measured",
                    ash::vk::EXT_PRESENT_TIMING_NAME.to_string_lossy(),
                    ash::vk::KHR_PRESENT_ID2_NAME.to_string_lossy(),
                );
            } else {
                tracing::info!(
                    "no present timing: the device offers it but this surface does \
                     not report it (present_id2 {}, stages {:?}), so a frame's \
                     arrival on the display cannot be measured",
                    surface_feedback.present_id2,
                    surface_feedback.present_stages,
                );
            }
        }

        let command_pool = Self::create_command_pool(&device, graphics_family)?;
        let descriptor_pool = Self::create_descriptor_pool(&device)?;

        let swapchain_loader = ash::khr::swapchain::Device::load(&instance, &device);
        tracing::debug!("vulkan: creating swapchain");
        let (
            swapchain,
            swapchain_format,
            swapchain_colour_space,
            present_mode,
            swapchain_extent,
            swapchain_images,
            swapchain_views,
        ) = Self::create_swapchain(
            crate::ColourSpace::default(),
            &instance,
            &surface_loader,
            &swapchain_loader,
            &device,
            pdevice,
            surface,
            &window,
            present_timing,
        )?;

        let present_feedback =
            Self::build_present_feedback(&instance, &device, swapchain, &surface_feedback, false);

        let hdr_metadata_fns =
            hdr_metadata.then(|| ash::ext::hdr_metadata::Device::load(&instance, &device));
        if hdr_metadata_fns.is_none() {
            tracing::info!(
                "no {}: an HDR stream cannot say how bright it is, and a compositor \
                 has to assume PQ's full 10000 nit range",
                ash::vk::EXT_HDR_METADATA_NAME.to_string_lossy()
            );
        }

        Ok(Self {
            entry,
            instance,
            surface_factory,
            surface,
            surface_loader,
            pdevice,
            device,
            decode_capable,
            unified_image_layouts,
            drm_format_modifier,
            pyro_queue,
            queue_lock,
            graphics_queue,
            compute_queue,
            graphics_family,
            compute_family,
            command_pool,
            swapchain_loader,
            swapchain,
            swapchain_format,
            present_mode,
            swapchain_colour_space,
            content_colour_space: crate::ColourSpace::default(),
            hdr_metadata: hdr_metadata_fns,
            content_metadata: None,
            swapchain_extent,
            swapchain_images,
            swapchain_views,
            descriptor_pool,
            device_clock,
            present_timing,
            surface_feedback,
            present_feedback,
            vblank: present_feedback::VblankModel::default(),
            present_timing_full_count: 0,
            present_timing_retired: false,
        })
    }

    /// Build the swapchain's timing feedback, if the surface will report any.
    ///
    /// Separate from swapchain creation because it has to happen again every
    /// time the swapchain is recreated: the feedback names a swapchain, and the
    /// driver's queue of past results belongs to that one.
    fn build_present_feedback(
        instance: &ash::Instance,
        device: &ash::Device,
        swapchain: vk::SwapchainKHR,
        support: &present_feedback::SurfaceFeedbackSupport,
        retired: bool,
    ) -> Option<present_feedback::PresentTimingFeedback> {
        // Retirement is permanent: rebuilding here is exactly how a driver that
        // cannot serve timing got a fresh chance to break the next present.
        if retired {
            return None;
        }
        present_feedback::PresentTimingFeedback::create(instance, device, swapchain, support)
    }

    fn create_instance(
        entry: &ash::Entry,
        window: &dyn crate::PresentSurface,
    ) -> Result<ash::Instance> {
        let app_name = unsafe { CStr::from_bytes_with_nul_unchecked(b"Nestri\0") };

        let dh = window.display_handle()?.as_raw();
        // Optional, and asked for by name rather than assumed: enabling an
        // instance extension the loader does not have fails instance creation
        // outright, which would cost every SDR session a window for something
        // only an HDR one needs.
        let has_colour_space_ext = unsafe { entry.enumerate_instance_extension_properties(None) }
            .map(|props| {
                props.iter().any(|p| {
                    p.extension_name_as_c_str()
                        .is_ok_and(|n| n == ash::ext::swapchain_colorspace::NAME)
                })
            })
            .unwrap_or(false);
        let mut ext_names_raw = vec![
            "VK_KHR_surface\0".as_ptr() as *const i8,
            "VK_KHR_get_physical_device_properties2\0".as_ptr() as *const i8,
            // Needed to ask a surface what it supports beyond the base
            // capabilities — present timing and present-id2 are both reported
            // through the `2` query and nowhere else. Without it the query
            // fails and every surface looks incapable.
            "VK_KHR_get_surface_capabilities2\0".as_ptr() as *const i8,
        ];

        // Enable validation layers when RUST_VK_VALIDATION=1 is set
        let debug_layers = if std::env::var("RUST_VK_VALIDATION").as_deref() == Ok("1") {
            tracing::debug!("vulkan: enabling validation layers");
            vec![std::ffi::CString::new("VK_LAYER_KHRONOS_validation")?]
        } else {
            Vec::new()
        };
        let debug_layer_ptrs: Vec<*const i8> = debug_layers.iter().map(|s| s.as_ptr()).collect();

        for ext in required_surface_extensions(dh)? {
            ext_names_raw.push(ext.as_ptr());
        }

        // Without this the surface reports `SRGB_NONLINEAR` and nothing else,
        // so an HDR swapchain cannot even be asked for. See
        // `swapchain_pair_for`.
        if has_colour_space_ext {
            ext_names_raw.push(ash::ext::swapchain_colorspace::NAME.as_ptr());
        } else {
            tracing::debug!("no VK_EXT_swapchain_colorspace; HDR content will present as SDR");
        }

        let app_info = vk::ApplicationInfo::default()
            .application_name(app_name)
            .application_version(0)
            .engine_name(app_name)
            .api_version(vk::make_api_version(0, 1, 3, 0));

        let mut create_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(&ext_names_raw);

        if !debug_layer_ptrs.is_empty() {
            create_info = create_info.enabled_layer_names(&debug_layer_ptrs);
        }

        unsafe { entry.create_instance(&create_info, None) }.context("create_instance")
    }

    fn pick_physical_device(
        entry: &ash::Entry,
        instance: &ash::Instance,
        surface_loader: &ash::khr::surface::Instance,
        surface: vk::SurfaceKHR,
    ) -> Result<(vk::PhysicalDevice, u32, u32)> {
        let pdevices = unsafe { instance.enumerate_physical_devices() }
            .context("enumerate_physical_devices")?;

        // `shaderDrawParameters` is a hard requirement — see `create_device`
        // for why our own vertex shaders declare the capability. It is optional
        // in Vulkan, so it belongs in selection: a device without it cannot run
        // this renderer and should lose to one that can, rather than being
        // picked and then failing at `vkCreateDevice`.
        let draws = |pd: vk::PhysicalDevice| -> bool {
            let mut vk11 = vk::PhysicalDeviceVulkan11Features::default();
            let mut features2 = vk::PhysicalDeviceFeatures2::default();
            // By hand, because this ash revision generates no
            // `ExtendsPhysicalDeviceFeatures2` trait and so no `push_next` on
            // the query side. `vk11` outlives the call below, which is the only
            // thing the safe builder would have been enforcing.
            features2.p_next = (&mut vk11 as *mut vk::PhysicalDeviceVulkan11Features).cast();
            unsafe { instance.get_physical_device_features2(pd, &mut features2) };
            vk11.shader_draw_parameters == vk::TRUE
        };

        // Graphics/compute families for a device that also supports our surface.
        let suitable = |pd: vk::PhysicalDevice| -> Option<(u32, u32)> {
            let props = unsafe { instance.get_physical_device_properties(pd) };
            let features = unsafe { instance.get_physical_device_features(pd) };
            let queue_families =
                unsafe { instance.get_physical_device_queue_family_properties(pd) };

            let mut graphics_family = None;
            let mut compute_family = None;
            for (i, qf) in queue_families.iter().enumerate() {
                let i = i as u32;
                if qf.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    && qf.queue_flags.contains(vk::QueueFlags::COMPUTE)
                {
                    if graphics_family.is_none() {
                        graphics_family = Some(i);
                    }
                } else if qf.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    && graphics_family.is_none()
                {
                    graphics_family = Some(i);
                } else if qf.queue_flags.contains(vk::QueueFlags::COMPUTE)
                    && compute_family.is_none()
                {
                    compute_family = Some(i);
                }
            }

            let gf = graphics_family.unwrap_or(0);
            let cf = compute_family.unwrap_or(gf);

            let surface_supported = unsafe {
                surface_loader
                    .get_physical_device_surface_support(pd, gf, surface)
                    .unwrap_or(false)
            };
            if surface_supported
                && props.device_type != vk::PhysicalDeviceType::CPU
                && features.geometry_shader == vk::TRUE
                && draws(pd)
            {
                Some((gf, cf))
            } else {
                None
            }
        };

        let decodes = |pd: vk::PhysicalDevice| -> bool {
            [
                pixelforge::Codec::H264,
                pixelforge::Codec::H265,
                pixelforge::Codec::AV1,
            ]
            .into_iter()
            .any(|codec| {
                let builder = pixelforge::vulkan::VideoContextBuilder::new().require_decode(codec);
                pf_device_requirements(&builder, entry, instance, pd).is_ok()
            })
        };

        // Whether `pd` is the GPU VA-API decodes on. A decoded picture then
        // stays on the GPU that renders it; on any other it crosses between
        // GPUs every frame, if the two drivers can share it at all.
        let vaapi_node = crate::decode::video::vaapi_render_node();
        let on_vaapi_node = |pd: vk::PhysicalDevice| -> bool {
            #[cfg(target_os = "linux")]
            {
                vaapi_node.is_some_and(|node| render_node::drives(instance, pd, node))
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = pd;
                false
            }
        };

        // Rendering and decoding on one GPU first: with Vulkan Video and VA-API
        // both, then with VA-API, then Vulkan Video on its own, and last
        // anything that can present -- whose decoder, if any, is on another
        // GPU.
        let tiers: [(&str, &dyn Fn(vk::PhysicalDevice) -> bool); 4] = [
            ("decodes with Vulkan Video and VA-API", &|pd| {
                decodes(pd) && on_vaapi_node(pd)
            }),
            ("decodes with VA-API", &|pd| on_vaapi_node(pd)),
            ("decodes with Vulkan Video", &|pd| decodes(pd)),
            ("presents", &|_| true),
        ];
        for (why, tier) in tiers {
            for &pd in &pdevices {
                if let Some((gf, cf)) = suitable(pd)
                    && tier(pd)
                {
                    let props = unsafe { instance.get_physical_device_properties(pd) };
                    let name = props
                        .device_name_as_c_str()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    tracing::info!("vulkan: rendering on {name}, which {why}");
                    if let Some(node) = vaapi_node
                        && !on_vaapi_node(pd)
                    {
                        tracing::warn!(
                            "VA-API decodes on {}, a different GPU from {name}; every VA-API \
                             picture will cross between them",
                            node.display()
                        );
                    }
                    return Ok((pd, gf, cf));
                }
            }
        }

        // Fallback to first device with surface support
        for &pd in &pdevices {
            let queue_families =
                unsafe { instance.get_physical_device_queue_family_properties(pd) };
            let gf = queue_families
                .iter()
                .enumerate()
                .find(|(_, qf)| qf.queue_flags.contains(vk::QueueFlags::GRAPHICS))
                .map(|(i, _)| i as u32)
                .unwrap_or(0);

            let surface_supported = unsafe {
                surface_loader
                    .get_physical_device_surface_support(pd, gf, surface)
                    .unwrap_or(false)
            };

            if surface_supported && draws(pd) {
                return Ok((pd, gf, gf));
            }
        }

        // Named, not generic. The two ways to get here are "no device can
        // present to this surface" and "every device that can is missing
        // `shaderDrawParameters`", and only the second is worth a bug report.
        anyhow::bail!(
            "no suitable physical device found: needs surface support and the \
             shaderDrawParameters feature, which every vertex shader here relies on"
        )
    }

    fn create_device(
        instance: &ash::Instance,
        pdevice: vk::PhysicalDevice,
        graphics_family: u32,
        compute_family: u32,
        decode_reqs: Option<&pixelforge::vulkan::DeviceRequirements>,
        pyro: Option<&(nespyro::DeviceRequirements, (u32, u32))>,
    ) -> Result<(ash::Device, bool, bool, bool, bool)> {
        // Two in the graphics family only when PyroWave takes the second; see
        // `pyro_queue`.
        let priorities = [1.0f32, 1.0];
        let count = |fam: u32| -> usize {
            match pyro {
                Some((_, (f, i))) if *f == fam => (*i as usize + 1).max(1),
                _ => 1,
            }
        };

        // Merge our queue families with pixelforge's, so the one device we
        // create has a queue for the decoder's video/transfer families too.
        let mut unique_families = vec![graphics_family];
        if compute_family != graphics_family {
            unique_families.push(compute_family);
        }
        if let Some(reqs) = decode_reqs {
            for &fam in &reqs.queue_families {
                if !unique_families.contains(&fam) {
                    unique_families.push(fam);
                }
            }
        }
        if let Some((_, (fam, _))) = pyro
            && !unique_families.contains(fam)
        {
            unique_families.push(*fam);
        }

        let queue_infos: Vec<vk::DeviceQueueCreateInfo> = unique_families
            .iter()
            .map(|&fam| {
                vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(fam)
                    .queue_priorities(&priorities[..count(fam)])
            })
            .collect();

        // Likewise merge extensions (deduplicated by name).
        // Optional, and asked for only when the device has it. Without it
        // GPU timestamps cannot be placed on the host clock; per decision 0041
        // hosts are customer-supplied, so its absence degrades rather than
        // fails — see `DeviceClock::new`.
        let available: Vec<std::ffi::CString> =
            unsafe { instance.enumerate_device_extension_properties(pdevice) }
                .unwrap_or_default()
                .iter()
                .filter_map(|p| p.extension_name_as_c_str().ok().map(|n| n.to_owned()))
                .collect();
        let has = |name: &std::ffi::CStr| available.iter().any(|n| n.as_c_str() == name);

        let calibrated_timestamps = has(ash::vk::KHR_CALIBRATED_TIMESTAMPS_NAME);

        // Optional in exactly the way the clock is: with it, a frame's arrival
        // on the display is a measurement; without it the client works and says
        // one line about what it cannot see. Both are needed — timings are
        // reported against a present id.
        let present_timing =
            has(ash::vk::EXT_PRESENT_TIMING_NAME) && has(ash::vk::KHR_PRESENT_ID2_NAME);

        // How the stream says how bright it is. Mesa turns this into the
        // Wayland colour-management protocol's mastering metadata, which is
        // what stops a compositor assuming PQ's default 10000 nit volume and
        // tone mapping a range the picture never uses. Optional: without it
        // the picture is still presented, just described less well.
        let hdr_metadata = has(ash::vk::EXT_HDR_METADATA_NAME);

        // Needed to tell the driver which tiled layout a VA-API picture was
        // written in. Using its structures without enabling it is invalid,
        // and works only because Mesa does not check.
        #[cfg(target_os = "linux")]
        let drm_format_modifier = has(ash::vk::EXT_IMAGE_DRM_FORMAT_MODIFIER_NAME);
        #[cfg(not(target_os = "linux"))]
        let drm_format_modifier = false;

        let mut ext_cstrs: Vec<&std::ffi::CStr> = vec![
            ash::vk::KHR_SWAPCHAIN_NAME,
            ash::vk::KHR_TIMELINE_SEMAPHORE_NAME,
            #[cfg(target_os = "linux")]
            ash::vk::KHR_EXTERNAL_MEMORY_FD_NAME,
            #[cfg(target_os = "linux")]
            ash::vk::EXT_EXTERNAL_MEMORY_DMA_BUF_NAME,
        ];
        if calibrated_timestamps {
            ext_cstrs.push(ash::vk::KHR_CALIBRATED_TIMESTAMPS_NAME);
        }
        if present_timing {
            ext_cstrs.push(ash::vk::EXT_PRESENT_TIMING_NAME);
            ext_cstrs.push(ash::vk::KHR_PRESENT_ID2_NAME);
        }
        if hdr_metadata {
            ext_cstrs.push(ash::vk::EXT_HDR_METADATA_NAME);
        }
        if drm_format_modifier {
            ext_cstrs.push(ash::vk::EXT_IMAGE_DRM_FORMAT_MODIFIER_NAME);
        }
        if let Some(reqs) = decode_reqs {
            for &ext in &reqs.extensions {
                if !ext_cstrs.contains(&ext) {
                    ext_cstrs.push(ext);
                }
            }
        }
        if let Some((reqs, _)) = pyro {
            for &ext in &reqs.extensions {
                if !ext_cstrs.contains(&ext) {
                    ext_cstrs.push(ext);
                }
            }
        }
        let device_extensions: Vec<*const std::os::raw::c_char> =
            ext_cstrs.iter().map(|c| c.as_ptr()).collect();

        // nespyro names the bits it needs and leaves where they go to us. Each
        // lands in whichever of the structs below holds it; one per Vulkan
        // version, because a per-feature struct may not be chained beside the
        // aggregate that contains it.
        let pf = pyro.map(|(r, _)| r.features).unwrap_or_default();

        let features = vk::PhysicalDeviceFeatures::default()
            .shader_int16(pf.shader_int16)
            .shader_storage_image_write_without_format(
                pf.shader_storage_image_write_without_format,
            );

        let mut vulkan_13_features = vk::PhysicalDeviceVulkan13Features::default()
            .dynamic_rendering(true)
            .synchronization2(true)
            .subgroup_size_control(pf.subgroup_size_control)
            .compute_full_subgroups(pf.compute_full_subgroups);

        // Timeline semaphores here rather than in their own struct, which may
        // not be chained beside this one.
        let mut vulkan_12_features = vk::PhysicalDeviceVulkan12Features::default()
            .timeline_semaphore(true)
            .storage_buffer8_bit_access(pf.storage_buffer_8bit_access)
            .shader_int8(pf.shader_int8)
            .shader_float16(pf.shader_float16)
            .buffer_device_address(pf.buffer_device_address);

        // `shaderDrawParameters` is required by our own vertex shaders, not by
        // anything we asked for directly. HLSL's `SV_VertexID` excludes the
        // draw's base vertex where Vulkan's `gl_VertexIndex` includes it, so
        // Slang lowers it as `gl_VertexIndex - gl_BaseVertex`, and reading
        // `gl_BaseVertex` needs this feature. Every draw here passes a first
        // vertex of zero, so the subtraction is a no-op — but the capability is
        // declared in the SPIR-V regardless, and a module declaring a capability
        // the device has not enabled is undefined behaviour, which the
        // validation layer reports as `VUID-VkShaderModuleCreateInfo-pCode-08740`.
        let mut draw_parameter_features = vk::PhysicalDeviceVulkan11Features::default()
            .shader_draw_parameters(true)
            .storage_buffer16_bit_access(pf.storage_buffer_16bit_access);

        let mut present_timing_features =
            vk::PhysicalDevicePresentTimingFeaturesEXT::default().present_timing(true);
        let mut present_id2_features =
            vk::PhysicalDevicePresentId2FeaturesKHR::default().present_id2(true);

        // Both bits, not just `unifiedImageLayouts`: the plain one leaves video
        // picture resources under the old layout rules, which is exactly the
        // case that decides whether the decoder can hand us its own images or
        // has to copy each picture into a private one. pixelforge puts the
        // extension in `reqs.extensions` (merged above) when the device can
        // support it, and is told separately that we enabled it, because Vulkan
        // offers no way to ask a device which features it was created with.
        //
        // Enabling the extension without these bits is worse than not having it
        // at all: pixelforge is told (via `declare_unified_image_layouts`) that
        // it may leave DPB pictures in `GENERAL`, which is only legal with the
        // feature on. A decode job with an invalid DPB layout hangs the video
        // engine. ANV does not advertise the extension yet, so the mismatch is
        // dormant there and only shows up on RADV/NVIDIA.
        let mut unified_layout_features =
            vk::PhysicalDeviceUnifiedImageLayoutsFeaturesKHR::default()
                .unified_image_layouts(true)
                .unified_image_layouts_video(true);

        let mut create_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_infos)
            .enabled_extension_names(&device_extensions)
            .enabled_features(&features)
            .push(&mut vulkan_13_features)
            .push(&mut vulkan_12_features)
            .push(&mut draw_parameter_features);

        if present_timing {
            create_info = create_info
                .push(&mut present_timing_features)
                .push(&mut present_id2_features);
        }

        if decode_reqs.is_some_and(|reqs| reqs.unified_image_layouts) {
            create_info = create_info.push(&mut unified_layout_features);
        }

        let device = unsafe { instance.create_device(pdevice, &create_info, None) }
            .context("create_device")?;
        Ok((
            device,
            calibrated_timestamps,
            present_timing,
            hdr_metadata,
            drm_format_modifier,
        ))
    }

    fn get_queues(
        device: &ash::Device,
        graphics_family: u32,
        compute_family: u32,
    ) -> (vk::Queue, vk::Queue) {
        let gq = unsafe { device.get_device_queue(graphics_family, 0) };
        let cq = if compute_family == graphics_family {
            gq
        } else {
            unsafe { device.get_device_queue(compute_family, 0) }
        };
        (gq, cq)
    }

    fn create_command_pool(device: &ash::Device, graphics_family: u32) -> Result<vk::CommandPool> {
        let info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(graphics_family);
        unsafe { device.create_command_pool(&info, None) }.context("create_command_pool")
    }

    /// The present mode to use when nothing asks for one.
    ///
    /// MAILBOX first: it hands a frame over without waiting for a refresh and
    /// still scans out whole frames, so it is the low-latency mode that does
    /// not tear.
    ///
    /// Then FIFO, and only then IMMEDIATE. IMMEDIATE used to come second, on
    /// the reasoning that it is the lower-latency of the two -- but the
    /// latency it saves is a fraction of a refresh and the cost is a visible
    /// tear line, and the pacer gives that fraction back by starting work so
    /// it finishes on the boundary rather than after it. A compositor that
    /// offers no MAILBOX, which is common on Wayland, was quietly getting the
    /// tearing mode.
    fn default_present_mode(available: &[vk::PresentModeKHR]) -> vk::PresentModeKHR {
        for mode in [
            vk::PresentModeKHR::MAILBOX,
            vk::PresentModeKHR::FIFO,
            vk::PresentModeKHR::IMMEDIATE,
        ] {
            if available.contains(&mode) {
                return mode;
            }
        }
        // Guaranteed present by the specification, so this is unreachable in
        // practice and still the right answer if it is not.
        vk::PresentModeKHR::FIFO
    }

    fn create_descriptor_pool(device: &ash::Device) -> Result<vk::DescriptorPool> {
        let pool_sizes = [
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(32),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(16),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(16),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::UNIFORM_BUFFER)
                .descriptor_count(32),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::SAMPLER)
                .descriptor_count(16),
        ];

        let info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(64)
            .pool_sizes(&pool_sizes)
            .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET);

        unsafe { device.create_descriptor_pool(&info, None) }.context("create_descriptor_pool")
    }

    /// The format and colour space to present `content` with, given what the
    /// surface offers.
    ///
    /// The pair matters more than either half. The convert shader writes values
    /// that are already transfer-encoded - whatever the stream carried, untouched -
    /// so what is presented is correct exactly when the presentation engine is told
    /// to read them the way they were encoded. An SDR stream with `SRGB_NONLINEAR`
    /// is a pass-through and right; a PQ stream with `SRGB_NONLINEAR` is the same
    /// pass-through and wrong, because the display then applies an sRGB curve to PQ
    /// values.
    ///
    /// This is also why the SDR format must be `UNORM` rather than `SRGB`: an
    /// `_SRGB` format encodes on write, and the values were encoded already.
    ///
    /// HDR asks for ten bits per channel, since PQ over eight bits bands visibly in
    /// exactly the dark gradients it exists to carry. When the surface cannot do it
    /// - no `VK_EXT_swapchain_colorspace`, or a display that is not in HDR mode -
    /// the SDR pair is returned instead, which is wrong for PQ but is the only
    /// thing that can be presented at all.
    fn swapchain_pair_for(
        content: crate::ColourSpace,
        surface_formats: &[vk::SurfaceFormatKHR],
    ) -> (vk::Format, vk::ColorSpaceKHR) {
        let offered = |format: vk::Format, space: vk::ColorSpaceKHR| {
            surface_formats
                .iter()
                .any(|f| f.format == format && f.color_space == space)
        };

        if content == crate::ColourSpace::Hdr2100Pq {
            // Ten-bit first, then half-float, which some compositors offer instead.
            for format in [
                vk::Format::A2B10G10R10_UNORM_PACK32,
                vk::Format::A2R10G10B10_UNORM_PACK32,
                vk::Format::R16G16B16A16_SFLOAT,
            ] {
                if offered(format, vk::ColorSpaceKHR::HDR10_ST2084_EXT) {
                    return (format, vk::ColorSpaceKHR::HDR10_ST2084_EXT);
                }
            }
            tracing::warn!(
                "this surface offers no HDR10 format; presenting PQ content as SDR, which will look flat and dark"
            );
        }

        for format in [vk::Format::B8G8R8A8_UNORM, vk::Format::R8G8B8A8_UNORM] {
            if offered(format, vk::ColorSpaceKHR::SRGB_NONLINEAR) {
                return (format, vk::ColorSpaceKHR::SRGB_NONLINEAR);
            }
        }

        // Nothing recognised. The first entry is what the surface leads with, and
        // presenting something beats refusing to open a window.
        surface_formats
            .first()
            .map(|f| (f.format, f.color_space))
            .unwrap_or((
                vk::Format::B8G8R8A8_UNORM,
                vk::ColorSpaceKHR::SRGB_NONLINEAR,
            ))
    }

    fn create_swapchain(
        content_colour_space: crate::ColourSpace,
        _instance: &ash::Instance,
        surface_loader: &ash::khr::surface::Instance,
        swapchain_loader: &ash::khr::swapchain::Device,
        device: &ash::Device,
        pdevice: vk::PhysicalDevice,
        surface: vk::SurfaceKHR,
        window: &dyn crate::PresentSurface,
        present_timing: bool,
    ) -> Result<(
        vk::SwapchainKHR,
        vk::Format,
        vk::ColorSpaceKHR,
        vk::PresentModeKHR,
        vk::Extent2D,
        Vec<vk::Image>,
        Vec<vk::ImageView>,
    )> {
        let surface_caps = unsafe {
            surface_loader
                .get_physical_device_surface_capabilities(pdevice, surface)
                .context("get_physical_device_surface_capabilities")?
        };

        let surface_formats = unsafe {
            surface_loader
                .get_physical_device_surface_formats(pdevice, surface)
                .context("get_physical_device_surface_formats")?
        };

        let present_modes = unsafe {
            surface_loader
                .get_physical_device_surface_present_modes(pdevice, surface)
                .context("get_physical_device_surface_present_modes")?
        };

        let (format, colour_space) =
            Self::swapchain_pair_for(content_colour_space, &surface_formats);

        // MAILBOX and IMMEDIATE hand a frame over as soon as it is ready, which
        // is what a latency-sensitive client wants; FIFO waits for a refresh.
        //
        // `NESTRI_PRESENT_MODE` overrides the choice, because the mode decides
        // what the display will say about itself: a swapchain not gated on
        // refresh has no refresh period to report, so present timing comes back
        // without one. Comparing the two needs a way to ask for each.
        let forced = std::env::var("NESTRI_PRESENT_MODE")
            .unwrap_or_default()
            .to_lowercase();
        let wanted = match forced.as_str() {
            "fifo" => Some(vk::PresentModeKHR::FIFO),
            "fifo_relaxed" => Some(vk::PresentModeKHR::FIFO_RELAXED),
            "fifo_latest_ready" => Some(vk::PresentModeKHR::FIFO_LATEST_READY),
            "mailbox" => Some(vk::PresentModeKHR::MAILBOX),
            "immediate" => Some(vk::PresentModeKHR::IMMEDIATE),
            "" => None,
            other => {
                tracing::warn!("NESTRI_PRESENT_MODE={other} is not a present mode; ignoring");
                None
            }
        };
        let present_mode = match wanted {
            Some(mode) if present_modes.contains(&mode) => mode,
            Some(mode) => {
                tracing::warn!("{mode:?} not supported by this surface; choosing normally");
                Self::default_present_mode(&present_modes)
            }
            None => Self::default_present_mode(&present_modes),
        };
        // Whether frames will be paced follows from this and nothing else,
        // so it is said here rather than left to be inferred.
        tracing::info!(
            "present mode: {present_mode:?} ({})",
            match present_mode {
                vk::PresentModeKHR::FIFO | vk::PresentModeKHR::FIFO_RELAXED =>
                    "frames paced onto the refresh",
                _ => "frames drawn on arrival; the compositor picks the newest at each refresh",
            }
        );

        let (sw, sh) = window.size();
        let width = sw.max(640);
        let height = sh.max(480);
        let extent = vk::Extent2D::default().width(width).height(height);

        let image_count = if surface_caps.max_image_count == 0 {
            (surface_caps.min_image_count + 1).max(2)
        } else {
            (surface_caps.min_image_count + 1).min(surface_caps.max_image_count)
        };

        let create_info = vk::SwapchainCreateInfoKHR::default()
            .surface(surface)
            .min_image_count(image_count)
            .image_format(format)
            .image_color_space(colour_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(surface_caps.current_transform)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(present_mode)
            .clipped(true);

        // Present timing has to be asked for *here*. Without this flag the
        // swapchain is not set up to record anything, and every later query
        // comes back empty or unsupported — which it did: the swapchain offered
        // only a stage-local time domain and the first read failed outright.
        let create_info = if present_timing {
            create_info.flags(vk::SwapchainCreateFlagsKHR::PRESENT_TIMING_EXT)
        } else {
            create_info
        };

        let swapchain = unsafe { swapchain_loader.create_swapchain(&create_info, None) }
            .context("create_swapchain")?;

        let images = unsafe { swapchain_loader.get_swapchain_images(swapchain) }
            .context("get_swapchain_images")?;

        let views: Vec<_> = images
            .iter()
            .map(|&img| {
                let view_info = vk::ImageViewCreateInfo::default()
                    .image(img)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(
                        vk::ImageSubresourceRange::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .base_mip_level(0)
                            .level_count(1)
                            .base_array_layer(0)
                            .layer_count(1),
                    );
                unsafe { device.create_image_view(&view_info, None).unwrap() }
            })
            .collect();

        Ok((
            swapchain,
            format,
            colour_space,
            present_mode,
            extent,
            images,
            views,
        ))
    }

    /// Tell the context what the stream carries.
    ///
    /// Returns whether the swapchain now needs recreating: the presentation
    /// engine has to be told how to read the values written to it, and that is
    /// a property of the swapchain, fixed when it is created. Handing PQ values
    /// to a swapchain declared `SRGB_NONLINEAR` does not fail, it just looks
    /// wrong, so this has to be acted on rather than reported.
    #[must_use]
    pub fn set_content_colour_space(&mut self, colour_space: crate::ColourSpace) -> bool {
        if self.content_colour_space == colour_space {
            return false;
        }
        self.content_colour_space = colour_space;
        let surface_formats = unsafe {
            self.surface_loader
                .get_physical_device_surface_formats(self.pdevice, self.surface)
        }
        .unwrap_or_default();
        let (_, wanted) = Self::swapchain_pair_for(colour_space, &surface_formats);
        wanted != self.swapchain_colour_space
    }

    /// Tell the compositor how bright this stream's picture goes.
    ///
    /// Remembered as well as applied, because metadata belongs to a swapchain
    /// and a swapchain that is rebuilt — for a resize, a colour space change,
    /// or an out-of-date present — comes back without it. Every rebuild
    /// re-applies whatever was last set.
    ///
    /// Only meaningful for PQ. An SDR swapchain's brightness is the display's
    /// business, and BT.2020 primaries would be a lie about an sRGB picture.
    pub fn set_hdr_metadata(&mut self, metadata: crate::HdrMetadata) {
        if !metadata.is_usable() {
            return;
        }
        if self.content_metadata == Some(metadata) {
            return;
        }
        self.content_metadata = Some(metadata);
        self.apply_hdr_metadata();
        tracing::info!(
            "stream mastered for {:.4}..{} nits, peak pixel {} nits, peak frame average {} nits",
            metadata.min_luminance,
            metadata.max_luminance,
            metadata.max_content_light_level,
            metadata.max_frame_average_light_level,
        );
    }

    /// Put the remembered metadata on the current swapchain.
    fn apply_hdr_metadata(&self) {
        let Some(ref fns) = self.hdr_metadata else {
            return;
        };
        let Some(metadata) = self.content_metadata else {
            return;
        };
        if self.swapchain_colour_space != vk::ColorSpaceKHR::HDR10_ST2084_EXT {
            return;
        }
        // BT.2020's own primaries and D65. The stream is BT.2020 PQ by the
        // time it reaches here, so the mastering display is described as one
        // that covers it -- there is no narrower truth available, since the
        // machine that rendered this never said what panel it had in mind.
        let point = |x: f32, y: f32| vk::XYColorEXT { x, y };
        let info = vk::HdrMetadataEXT::default()
            .display_primary_red(point(0.708, 0.292))
            .display_primary_green(point(0.170, 0.797))
            .display_primary_blue(point(0.131, 0.046))
            .white_point(point(0.3127, 0.3290))
            .max_luminance(metadata.max_luminance)
            .min_luminance(metadata.min_luminance)
            .max_content_light_level(metadata.max_content_light_level)
            .max_frame_average_light_level(metadata.max_frame_average_light_level);
        unsafe { fns.set_hdr_metadata(&[self.swapchain], &[info]) };
    }

    pub fn recreate_swapchain(&mut self, window: &dyn crate::PresentSurface) -> Result<()> {
        // The feedback names the old swapchain and the driver's queue of past
        // results belongs to it, so it goes with it. The phase goes too: a new
        // swapchain says nothing about where the display was.
        self.present_feedback = None;
        self.vblank.reset_phase();
        self.wait_idle().context("device_wait_idle")?;
        unsafe {
            for &view in &self.swapchain_views {
                self.device.destroy_image_view(view, None);
            }
            self.swapchain_loader
                .destroy_swapchain(self.swapchain, None);
        }

        let (swapchain, format, colour_space, present_mode, extent, images, views) =
            Self::create_swapchain(
                self.content_colour_space,
                &self.instance,
                &self.surface_loader,
                &self.swapchain_loader,
                &self.device,
                self.pdevice,
                self.surface,
                window,
                self.present_timing,
            )?;

        self.swapchain = swapchain;
        self.swapchain_format = format;
        self.swapchain_colour_space = colour_space;
        self.present_mode = present_mode;
        self.swapchain_extent = extent;
        self.swapchain_images = images;
        self.swapchain_views = views;
        self.present_feedback = Self::build_present_feedback(
            &self.instance,
            &self.device,
            self.swapchain,
            &self.surface_feedback,
            self.present_timing_retired,
        );
        // Metadata is swapchain state and did not survive the one that was
        // just destroyed. Set again rather than assumed, because a rebuild is
        // routine: a resize, a colour space change, an out-of-date present.
        self.apply_hdr_metadata();
        Ok(())
    }
}
impl Drop for VkCtx {
    fn drop(&mut self) {
        // Before anything else, and before the field drops that would otherwise
        // do it *after* this function runs. The clock owns a thread that calls
        // into the device once a second; `destroy_device` below is what that
        // thread must not outlive. Dropping it here joins that thread while the
        // device is still valid.
        drop(self.device_clock.take());

        let _ = self.wait_idle();
        unsafe {
            for &view in &self.swapchain_views {
                self.device.destroy_image_view(view, None);
            }
            self.swapchain_loader
                .destroy_swapchain(self.swapchain, None);
            self.device
                .destroy_descriptor_pool(self.descriptor_pool, None);
            self.device.destroy_command_pool(self.command_pool, None);
            self.device.destroy_device(None);
            // The surface must go before the instance that owns it. It lives in
            // `surface_factory`, whose own Drop runs *after* this one — field
            // drops follow the struct's Drop impl — so leaving it to the factory
            // destroyed the instance first and then handed a dead instance to
            // vkDestroySurfaceKHR. Take it here instead; the factory's Drop then
            // finds None and does nothing.
            if let Some(surface) = self.surface_factory.surface.take() {
                self.surface_loader.destroy_surface(surface, None);
            }
            self.instance.destroy_instance(None);
        }
    }
}

pub fn find_memory_type(
    instance: &ash::Instance,
    pdevice: vk::PhysicalDevice,
    type_filter: u32,
    properties: vk::MemoryPropertyFlags,
) -> Result<u32> {
    let mem_props = unsafe { instance.get_physical_device_memory_properties(pdevice) };
    for i in 0..mem_props.memory_type_count {
        if (type_filter & (1 << i)) != 0
            && mem_props.memory_types[i as usize]
                .property_flags
                .contains(properties)
        {
            return Ok(i);
        }
    }
    anyhow::bail!("no suitable memory type")
}

pub fn create_image(
    device: &ash::Device,
    instance: &ash::Instance,
    pdevice: vk::PhysicalDevice,
    width: u32,
    height: u32,
    format: vk::Format,
    tiling: vk::ImageTiling,
    usage: vk::ImageUsageFlags,
    properties: vk::MemoryPropertyFlags,
) -> Result<(vk::Image, vk::DeviceMemory)> {
    let image_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .format(format)
        .tiling(tiling)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .samples(vk::SampleCountFlags::TYPE_1);

    let image = unsafe { device.create_image(&image_info, None) }.context("create_image")?;

    let mem_reqs = unsafe { device.get_image_memory_requirements(image) };
    let mem_type = find_memory_type(instance, pdevice, mem_reqs.memory_type_bits, properties)?;

    let alloc_info = vk::MemoryAllocateInfo::default()
        .allocation_size(mem_reqs.size)
        .memory_type_index(mem_type);

    let memory = unsafe { device.allocate_memory(&alloc_info, None) }.context("allocate_memory")?;

    unsafe {
        device
            .bind_image_memory(image, memory, 0)
            .context("bind_image_memory")?;
    }

    Ok((image, memory))
}

pub fn create_image_view(
    device: &ash::Device,
    image: vk::Image,
    format: vk::Format,
    aspect: vk::ImageAspectFlags,
) -> Result<vk::ImageView> {
    let info = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .subresource_range(
            vk::ImageSubresourceRange::default()
                .aspect_mask(aspect)
                .base_mip_level(0)
                .level_count(1)
                .base_array_layer(0)
                .layer_count(1),
        );
    unsafe { device.create_image_view(&info, None) }.context("create_image_view")
}

pub fn create_buffer(
    device: &ash::Device,
    instance: &ash::Instance,
    pdevice: vk::PhysicalDevice,
    size: u64,
    usage: vk::BufferUsageFlags,
    properties: vk::MemoryPropertyFlags,
) -> Result<(vk::Buffer, vk::DeviceMemory)> {
    let buffer_info = vk::BufferCreateInfo::default()
        .size(size)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);

    let buffer = unsafe { device.create_buffer(&buffer_info, None) }.context("create_buffer")?;

    let mem_reqs = unsafe { device.get_buffer_memory_requirements(buffer) };
    let mem_type = find_memory_type(instance, pdevice, mem_reqs.memory_type_bits, properties)?;

    let alloc_info = vk::MemoryAllocateInfo::default()
        .allocation_size(mem_reqs.size)
        .memory_type_index(mem_type);

    let memory = unsafe { device.allocate_memory(&alloc_info, None) }.context("allocate_memory")?;

    unsafe {
        device
            .bind_buffer_memory(buffer, memory, 0)
            .context("bind_buffer_memory")?;
    }

    Ok((buffer, memory))
}

pub fn allocate_command_buffer(
    device: &ash::Device,
    pool: vk::CommandPool,
) -> Result<vk::CommandBuffer> {
    let info = vk::CommandBufferAllocateInfo::default()
        .command_pool(pool)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(1);
    let bufs =
        unsafe { device.allocate_command_buffers(&info) }.context("allocate_command_buffers")?;
    Ok(bufs[0])
}

pub fn begin_command_buffer(device: &ash::Device, cmd: vk::CommandBuffer) -> Result<()> {
    let info =
        vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    unsafe { device.begin_command_buffer(cmd, &info) }.context("begin_command_buffer")
}

pub fn end_command_buffer(device: &ash::Device, cmd: vk::CommandBuffer) -> Result<()> {
    unsafe { device.end_command_buffer(cmd) }.context("end_command_buffer")
}

pub fn submit_and_wait(
    device: &ash::Device,
    queue: vk::Queue,
    lock: &nespyro::QueueLock,
    cmd: vk::CommandBuffer,
) -> Result<()> {
    let submit = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&cmd));
    let _guard = lock.lock();
    unsafe {
        device
            .queue_submit(queue, &[submit], vk::Fence::null())
            .context("queue_submit")?;
        device.queue_wait_idle(queue).context("queue_wait_idle")?;
    }
    Ok(())
}

pub fn create_shader_module(device: &ash::Device, spirv: &[u32]) -> Result<vk::ShaderModule> {
    let info = vk::ShaderModuleCreateInfo::default().code(spirv);
    unsafe { device.create_shader_module(&info, None) }.context("create_shader_module")
}

#[cfg(test)]
mod swapchain_pair_tests {
    use super::VkCtx;
    use crate::ColourSpace;
    use ash::vk;

    fn pair(format: vk::Format, space: vk::ColorSpaceKHR) -> vk::SurfaceFormatKHR {
        vk::SurfaceFormatKHR {
            format,
            color_space: space,
        }
    }

    fn sdr_only() -> Vec<vk::SurfaceFormatKHR> {
        vec![pair(
            vk::Format::B8G8R8A8_UNORM,
            vk::ColorSpaceKHR::SRGB_NONLINEAR,
        )]
    }

    fn with_hdr() -> Vec<vk::SurfaceFormatKHR> {
        vec![
            pair(
                vk::Format::B8G8R8A8_UNORM,
                vk::ColorSpaceKHR::SRGB_NONLINEAR,
            ),
            pair(
                vk::Format::A2B10G10R10_UNORM_PACK32,
                vk::ColorSpaceKHR::HDR10_ST2084_EXT,
            ),
        ]
    }

    #[test]
    fn sdr_presents_through_srgb_nonlinear() {
        let (format, space) = VkCtx::swapchain_pair_for(ColourSpace::Sdr709, &with_hdr());
        assert_eq!(format, vk::Format::B8G8R8A8_UNORM);
        assert_eq!(space, vk::ColorSpaceKHR::SRGB_NONLINEAR);
    }

    /// An `_SRGB` format would encode a second time over values the stream
    /// already carried encoded, so the SDR format has to be `UNORM`.
    #[test]
    fn sdr_never_picks_an_srgb_format() {
        let offered = vec![
            pair(vk::Format::B8G8R8A8_SRGB, vk::ColorSpaceKHR::SRGB_NONLINEAR),
            pair(
                vk::Format::B8G8R8A8_UNORM,
                vk::ColorSpaceKHR::SRGB_NONLINEAR,
            ),
        ];
        let (format, _) = VkCtx::swapchain_pair_for(ColourSpace::Sdr709, &offered);
        assert_eq!(format, vk::Format::B8G8R8A8_UNORM);
    }

    #[test]
    fn pq_presents_through_hdr10_at_ten_bits() {
        let (format, space) = VkCtx::swapchain_pair_for(ColourSpace::Hdr2100Pq, &with_hdr());
        assert_eq!(format, vk::Format::A2B10G10R10_UNORM_PACK32);
        assert_eq!(space, vk::ColorSpaceKHR::HDR10_ST2084_EXT);
    }

    /// The regression this whole function exists for: PQ used to be handed to
    /// a hardcoded `SRGB_NONLINEAR` swapchain, so `--colour-space hdr` could
    /// not produce a correct picture on any display.
    #[test]
    fn pq_does_not_silently_take_the_sdr_pair_when_hdr_exists() {
        let (_, space) = VkCtx::swapchain_pair_for(ColourSpace::Hdr2100Pq, &with_hdr());
        assert_ne!(space, vk::ColorSpaceKHR::SRGB_NONLINEAR);
    }

    #[test]
    fn pq_falls_back_to_sdr_when_the_surface_has_no_hdr() {
        let (format, space) = VkCtx::swapchain_pair_for(ColourSpace::Hdr2100Pq, &sdr_only());
        assert_eq!(format, vk::Format::B8G8R8A8_UNORM);
        assert_eq!(space, vk::ColorSpaceKHR::SRGB_NONLINEAR);
    }

    #[test]
    fn an_unrecognised_surface_still_opens_a_window() {
        let odd = vec![pair(
            vk::Format::R5G6B5_UNORM_PACK16,
            vk::ColorSpaceKHR::SRGB_NONLINEAR,
        )];
        let (format, _) = VkCtx::swapchain_pair_for(ColourSpace::Sdr709, &odd);
        assert_eq!(format, vk::Format::R5G6B5_UNORM_PACK16);

        let (format, _) = VkCtx::swapchain_pair_for(ColourSpace::Sdr709, &[]);
        assert_eq!(format, vk::Format::B8G8R8A8_UNORM);
    }
}

/// The queue nespyro decodes on.
///
/// The compute-only family's first queue when there is one: nesrecon never
/// submits to it, and pixelforge, which may, submits from the same decode
/// thread nespyro does, so the two are serialised by that thread. Otherwise a
/// second queue in the graphics family, if it has one. Otherwise the render
/// thread's own queue, shared under [`VkCtx::queue_lock`] -- which is every
/// Intel GPU under ANV, whose one family has one queue.
pub fn pyro_queue(
    families: &[vk::QueueFamilyProperties],
    graphics_family: u32,
    compute_family: u32,
) -> (u32, u32) {
    if compute_family != graphics_family {
        return (compute_family, 0);
    }
    match families.get(graphics_family as usize) {
        Some(f) if f.queue_count >= 2 => (graphics_family, 1),
        _ => (graphics_family, 0),
    }
}

impl VkCtx {
    /// `vkDeviceWaitIdle`, under the queue lock it needs; see
    /// [`VkCtx::queue_lock`].
    pub fn wait_idle(&self) -> Result<(), vk::Result> {
        let _guard = self.queue_lock.lock();
        unsafe { self.device.device_wait_idle() }
    }
}
