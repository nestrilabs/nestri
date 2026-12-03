//! Importing a compositor window's DMA-BUF into a Vulkan image pixelforge reads.
//!
//! nescope sends a [`BufferFrame`] and, as one `SCM_RIGHTS` message, its plane
//! descriptors followed by a mandatory sync fd. This module turns that into a
//! `vk::Image` over the same memory — no copy — and owns the image and its
//! imported memory together.
//!
//! # Checked before anything is created
//!
//! `vkCreateImage` succeeds or fails on questions the driver has already
//! answered: whether it can import this fourcc at this modifier, and with which
//! usage. A refusal discovered at creation time is a driver error string that
//! names no window; the two `vkGetPhysicalDevice*` queries here ask the same
//! question first and turn a "no" into a typed [`ImportError`]. Nothing is
//! created for a frame the device cannot import.
//!
//! # The sync fd is not imported
//!
//! A sync_file is a readiness fence, not memory. It travels with the frame and
//! this module polls it, with a bounded timeout, before creating any image; it
//! is not part of the Vulkan import and is not consumed. Every frame on the
//! wire has one (see the window IPC's descriptor rule), and a short descriptor
//! list is refused here rather than silently imported unfenced.
//!
//! # Linear and modifier-tiled buffers
//!
//! The image is always `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT`. A linear
//! buffer is `DRM_FORMAT_MOD_LINEAR` (zero), which is a modifier like any other
//! to Vulkan: the plane layouts from the frame go into an explicit create
//! info, and the driver is told the modifier rather than left to infer rows.

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;

use nesprotocol::v4::ids::WindowId;
use nesprotocol::v4::window_ipc::BufferFrame;
use pf_ash::vk;
use pf_ash::vk::TaggedStructure;
use pixelforge::Codec;
use pixelforge::vulkan::VideoContext;

use crate::v4::host::FrameImporter;

/// `DRM_FORMAT_MOD_LINEAR`: rows one after another, `stride` bytes apart.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// `DRM_FORMAT_MOD_INVALID`: the producer declined to name a layout. It is not
/// a modifier a consumer can import, so it is refused like any unknown one.
pub const DRM_FORMAT_MOD_INVALID: u64 = (1u64 << 56) - 1;

/// Build a DRM fourcc from its four characters, as `drm_fourcc.h` does.
const fn fourcc(code: &[u8; 4]) -> u32 {
    (code[0] as u32) | (code[1] as u32) << 8 | (code[2] as u32) << 16 | (code[3] as u32) << 24
}

/// The compositor formats this importer accepts, as DRM fourcc codes.
///
/// The alpha and non-alpha forms of one memory layout are the same Vulkan
/// format: the fourth channel is read as alpha or ignored by the converter,
/// not by the image. The BGR and RGB orders (`DRM_FORMAT_ARGB8888` vs
/// `DRM_FORMAT_ABGR8888`) are not the same layout and map to different Vulkan
/// formats.
pub mod drm_format {
    use super::fourcc;

    /// 32-bit, B G R X in memory.
    pub const XRGB8888: u32 = fourcc(b"XR24");
    /// 32-bit, B G R A in memory.
    pub const ARGB8888: u32 = fourcc(b"AR24");
    /// 32-bit, R G B X in memory.
    pub const XBGR8888: u32 = fourcc(b"XB24");
    /// 32-bit, R G B A in memory.
    pub const ABGR8888: u32 = fourcc(b"AB24");
}

/// One compositor frame, imported and owned until it is dropped.
///
/// Dropping the frame destroys the image and frees the imported memory. The
/// caller must have finished every encode that reads it; the encoder's own
/// [`SourceImage`](pixelforge::SourceImage) does that when it is dropped, and
/// it must be dropped before this.
pub struct ImportedWindow {
    /// The window the frame shows.
    pub window: WindowId,
    /// The per-window frame sequence it was exported with.
    pub seq: u32,
    /// Buffer width in pixels.
    pub width: u32,
    /// Buffer height in pixels.
    pub height: u32,
    /// The DRM fourcc the compositor committed.
    pub fourcc: u32,
    /// The DRM format modifier the compositor committed.
    pub modifier: u64,
    /// The image over the imported memory.
    pub image: vk::Image,
    /// The Vulkan format that fourcc holds.
    pub format: vk::Format,
    /// The context the image belongs to; destroying it needs the device.
    context: VideoContext,
    /// The imported memory bound to the image.
    memory: vk::DeviceMemory,
}

impl std::fmt::Debug for ImportedWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportedWindow")
            .field("window", &self.window)
            .field("seq", &self.seq)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("fourcc", &self.fourcc)
            .field("modifier", &self.modifier)
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

impl Drop for ImportedWindow {
    fn drop(&mut self) {
        let device = self.context.device();
        // SAFETY: the image and the memory were created together in
        // `create_imported_image`, were never destroyed, and every encode that
        // read the image is ordered before this drop by the caller.
        unsafe {
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
    }
}

/// The process's compositor importer: one [`VideoContext`], one import path.
///
/// The host holds this behind its [`FrameImporter`] seam, so the frame path
/// never handles Vulkan directly. The context is shared with the encoder pool:
/// importing and encoding on the same device is what makes the handoff a
/// `vk::Image` rather than a copy.
pub struct CompositorImporter {
    context: VideoContext,
}

impl CompositorImporter {
    /// An importer that turns compositor buffers into images on `context`.
    pub fn new(context: VideoContext) -> Self {
        Self { context }
    }
}

impl FrameImporter<ImportedWindow> for CompositorImporter {
    fn import(
        &self,
        frame: &BufferFrame,
        fds: &[OwnedFd],
    ) -> Result<Arc<ImportedWindow>, ImportError> {
        import_window_frame(&self.context, frame, fds).map(Arc::new)
    }
}

/// Why a compositor frame could not be imported.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ImportError {
    /// The frame carries no plane descriptors.
    #[error("frame has no plane descriptors")]
    NoPlanes,

    /// The descriptor list is shorter than one plane fd per plane plus the
    /// mandatory sync fd.
    #[error("frame carries {fds} descriptors, expected {planes} plane fds and one sync fd")]
    MissingSyncFd { planes: usize, fds: usize },

    /// The descriptor list is longer than one plane fd per plane plus the
    /// mandatory sync fd.
    #[error("frame carries {fds} descriptors, expected {planes} plane fds and one sync fd")]
    ExtraDescriptors { planes: usize, fds: usize },

    /// Two plane descriptors name different buffer objects. A Vulkan image
    /// imports one DMA-BUF; its planes are offsets inside it, not separate
    /// buffers.
    #[error("plane {plane} names a different buffer object than plane 0")]
    MismatchedPlaneFds { plane: usize },

    /// The fourcc is not one of the layouts this importer reads.
    #[error("unknown DRM fourcc {fourcc:#010x}")]
    UnknownFourcc { fourcc: u32 },

    /// The device does not know the modifier for this format, so it cannot lay
    /// out an image over it. Refused before `vkCreateImage`.
    #[error("modifier {modifier:#018x} is unknown for fourcc {fourcc:#010x} on this device")]
    UnknownModifier { fourcc: u32, modifier: u64 },

    /// The device does not import DMA-BUF memory for this format at all.
    /// Refused before `vkCreateImage`.
    #[error("the device does not import {fourcc:#010x} from a DMA-BUF")]
    UnsupportedExternalMemory { fourcc: u32 },

    /// The device knows the modifier but cannot import a DMA-BUF with it for
    /// the usage an encode needs. Refused before `vkCreateImage`.
    #[error("modifier {modifier:#018x} is not importable for fourcc {fourcc:#010x} on this device")]
    UnsupportedModifier { fourcc: u32, modifier: u64 },

    /// The frame's plane count disagrees with what the modifier defines.
    #[error("modifier {modifier:#018x} defines {expected} planes, the frame carries {actual}")]
    PlaneCountMismatch {
        modifier: u64,
        expected: usize,
        actual: usize,
    },

    /// A plane has no rows to read.
    #[error("plane {plane} has a zero stride")]
    PlaneGeometry { plane: usize },

    /// The imported memory has no type in common with the image's requirement.
    #[error("no memory type can be both imported from the DMA-BUF and used by the image")]
    NoMemoryType,

    /// The frame's sync fd did not signal within the bounded wait.
    ///
    /// The buffer may still be in flight, so importing it would let an encoder
    /// read pixels the compositor is writing. Refused before any image exists;
    /// the frame is dropped and its buffer acknowledged.
    #[error("the frame's sync fence did not signal within {timeout_ms} ms")]
    FenceTimeout {
        /// How long the importer waited, in milliseconds.
        timeout_ms: u64,
    },

    /// A Vulkan call failed. The string names the call, not a window: the
    /// caller logs it once per window and modifier.
    #[error("{call} failed: {error}")]
    Vulkan { call: &'static str, error: String },
}

/// How long a frame's sync fence may take to signal before the frame is
/// refused.
///
/// The compositor exports the fence for a committed buffer, so a healthy one
/// signals almost immediately; 100 ms is long enough for a GPU to finish the
/// preceding frame and short enough that a stuck fence does not stall the host
/// loop behind it. A frame that misses this is dropped (and acked), never
/// imported unfenced.
pub const FENCE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);

/// Import a compositor window's DMA-BUF as an image an encoder can read.
///
/// `fds` is the wire's descriptor list: one descriptor per plane, in the
/// frame's plane order, then exactly one sync fd. The sync fd is a fence, not
/// memory: it is waited on here, with [`FENCE_TIMEOUT`], before a single
/// Vulkan object is created, and it is neither imported nor closed.
///
/// The image is created only after the fence has signalled and the device has
/// confirmed that this exact fourcc, modifier and usage are importable. A
/// fence that does not signal, or a device that says no, gets a typed
/// [`ImportError`], never a half-created image.
pub fn import_window_frame(
    context: &VideoContext,
    frame: &BufferFrame,
    fds: &[OwnedFd],
) -> Result<ImportedWindow, ImportError> {
    check_descriptors(frame, fds.len())?;
    // The fence comes before everything else: a buffer the compositor may
    // still be writing is not a source, and no image may be made for it.
    wait_for_fence(fds.last().expect("checked descriptors"), FENCE_TIMEOUT)?;
    let format = format_for_fourcc(frame.fourcc).ok_or(ImportError::UnknownFourcc {
        fourcc: frame.fourcc,
    })?;

    // Every plane descriptor must name the buffer the first one does. Vulkan
    // imports one DMA-BUF per image; the other planes are offsets into it.
    let plane_fds = &fds[..frame.planes.len()];
    for (plane, fd) in plane_fds.iter().enumerate().skip(1) {
        if !same_buffer(plane_fds[0].as_raw_fd(), fd.as_raw_fd()) {
            return Err(ImportError::MismatchedPlaneFds { plane });
        }
    }

    if frame.modifier == DRM_FORMAT_MOD_INVALID {
        // "I did not name a layout" is not the same as "linear"; a consumer
        // that guessed would read the producer's tiling wrong.
        return Err(ImportError::UnknownModifier {
            fourcc: frame.fourcc,
            modifier: frame.modifier,
        });
    }

    let support = query_support(context, frame, format)?;
    let plan = plan_import(frame, Some(&support))?;
    create_imported_image(context, frame, &plan, &plane_fds[0])
}

/// Check the descriptor list against the frame's plane count.
///
/// Split from the Vulkan path so the refusal is a pure function of the wire
/// message: a frame with no fence is refused before a device is touched.
fn check_descriptors(frame: &BufferFrame, descriptors: usize) -> Result<(), ImportError> {
    let planes = frame.planes.len();
    if planes == 0 {
        return Err(ImportError::NoPlanes);
    }
    let expected = planes + 1;
    if descriptors < expected {
        return Err(ImportError::MissingSyncFd {
            planes,
            fds: descriptors,
        });
    }
    if descriptors > expected {
        return Err(ImportError::ExtraDescriptors {
            planes,
            fds: descriptors,
        });
    }
    Ok(())
}

/// Wait for one frame's sync fence to signal, or refuse the frame.
///
/// A sync_file becomes readable when the work that produced the buffer has
/// finished; polling it is the only read-side synchronization 2B1 has. The wait
/// is bounded so a fence that is never signalled costs one dropped frame and an
/// ack, not the host loop. `POLLERR`/`POLLNVAL`/`POLLHUP` are refusals too: a
/// fence that cannot be polled says nothing about the buffer being complete.
///
/// Crate-visible because the ordering tests prove the wait with a real pipe
/// fence: the same function the production importer calls, with a bound a test
/// can hold unsignalled long enough to observe.
pub(crate) fn wait_for_fence(
    fd: &OwnedFd,
    timeout: std::time::Duration,
) -> Result<(), ImportError> {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
    // SAFETY: one valid `pollfd` for the duration of the call; `poll` does not
    // retain the pointer.
    let result = unsafe { libc::poll(&mut poll, 1, millis) };
    if result == 0 {
        return Err(ImportError::FenceTimeout {
            timeout_ms: timeout.as_millis() as u64,
        });
    }
    if result < 0 {
        return Err(ImportError::Vulkan {
            call: "poll(sync fd)",
            error: std::io::Error::last_os_error().to_string(),
        });
    }
    // A sync_file is readable once it has signalled. `POLLIN` is that signal;
    // `POLLHUP` alone (a closed pipe with no data) says nothing about the
    // buffer being complete, and is a refusal.
    if poll.revents & libc::POLLIN == 0 {
        return Err(ImportError::Vulkan {
            call: "poll(sync fd)",
            error: format!("the fence reported revents {:#x}", poll.revents),
        });
    }
    Ok(())
}

/// The Vulkan format a compositor fourcc holds, for the layouts this importer
/// reads. Anything else is `None` and is refused; the importer never guesses a
/// layout it was not given.
fn format_for_fourcc(fourcc: u32) -> Option<vk::Format> {
    use drm_format::*;
    Some(match fourcc {
        XRGB8888 | ARGB8888 => vk::Format::B8G8R8A8_UNORM,
        XBGR8888 | ABGR8888 => vk::Format::R8G8B8A8_UNORM,
        _ => return None,
    })
}

/// Whether two descriptors name the same DMA-BUF.
///
/// `dup` gives a new descriptor number onto the same file, and the compositor
/// sends exactly that. Two planes of one buffer therefore share `st_dev` and
/// `st_ino`; two different buffers do not.
fn same_buffer(a: std::os::fd::RawFd, b: std::os::fd::RawFd) -> bool {
    let mut left = std::mem::MaybeUninit::<libc::stat>::uninit();
    let mut right = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: both fds are live for the call and both out-pointers are valid
    // for one `stat`.
    let (a_ok, b_ok) = unsafe {
        (
            libc::fstat(a, left.as_mut_ptr()),
            libc::fstat(b, right.as_mut_ptr()),
        )
    };
    if a_ok != 0 || b_ok != 0 {
        return false;
    }
    // SAFETY: fstat returned 0 for both, so both are initialised.
    let (left, right) = unsafe { (left.assume_init(), right.assume_init()) };
    left.st_dev == right.st_dev && left.st_ino == right.st_ino
}

/// What the device says about one fourcc/modifier pair.
#[derive(Debug, Clone, Copy)]
struct ImportSupport {
    fourcc: u32,
    modifier: u64,
    /// How many memory planes the modifier defines for the format.
    plane_count: u32,
    /// The usage the image can be created with, including
    /// `VIDEO_ENCODE_SRC_KHR` when the device takes the buffer for an encode
    /// directly.
    usage: vk::ImageUsageFlags,
}

/// The image to create, worked out from the frame and the device's answer.
struct ImportPlan {
    format: vk::Format,
    modifier: u64,
    plane_count: u32,
    usage: vk::ImageUsageFlags,
    layouts: Vec<vk::SubresourceLayout>,
}

/// Turn a frame and a device answer into a create plan, refusing everything
/// the device has not said yes to.
///
/// This is where an unsupported modifier stops: it returns a typed error and
/// nothing has been created, which is what lets the caller keep the window in
/// the catalog and mark it `NONE` instead of logging a `vkCreateImage` string.
fn plan_import(
    frame: &BufferFrame,
    support: Option<&ImportSupport>,
) -> Result<ImportPlan, ImportError> {
    let format = format_for_fourcc(frame.fourcc).ok_or(ImportError::UnknownFourcc {
        fourcc: frame.fourcc,
    })?;
    if frame.modifier == DRM_FORMAT_MOD_INVALID {
        // "I did not name a layout" is not the same as "linear"; a consumer
        // that guessed would read the producer's tiling wrong.
        return Err(ImportError::UnknownModifier {
            fourcc: frame.fourcc,
            modifier: frame.modifier,
        });
    }
    let support = support
        .filter(|s| s.fourcc == frame.fourcc && s.modifier == frame.modifier)
        .ok_or(ImportError::UnsupportedModifier {
            fourcc: frame.fourcc,
            modifier: frame.modifier,
        })?;
    if support.plane_count as usize != frame.planes.len() {
        return Err(ImportError::PlaneCountMismatch {
            modifier: frame.modifier,
            expected: support.plane_count as usize,
            actual: frame.planes.len(),
        });
    }
    let layouts = frame
        .planes
        .iter()
        .enumerate()
        .map(|(plane, p)| {
            if p.stride == 0 {
                return Err(ImportError::PlaneGeometry { plane });
            }
            Ok(vk::SubresourceLayout {
                offset: p.offset as u64,
                size: 0,
                row_pitch: p.stride as u64,
                array_pitch: 0,
                depth_pitch: 0,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ImportPlan {
        format,
        modifier: frame.modifier,
        plane_count: support.plane_count,
        usage: support.usage,
        layouts,
    })
}

/// Ask the device whether it can import `frame`'s fourcc and modifier.
///
/// Two questions, both asked before any object exists:
///
/// 1. `vkGetPhysicalDeviceFormatProperties2` with a
///    `DrmFormatModifierPropertiesListEXT`: does the device know the modifier
///    for this format, and how many planes does it define?
/// 2. `vkGetPhysicalDeviceImageFormatProperties2` with the external-memory and
///    DRM-modifier `pNext` chain: can a `DMA_BUF` image of that format,
///    modifier and usage be imported, and is it large enough?
///
/// The second is asked for `TRANSFER_SRC | SAMPLED` first — the usage a
/// `SourceImage` copies or samples for the colour converter — and then, when
/// the device encodes at all, with `VIDEO_ENCODE_SRC_KHR` and the H.264 profile
/// added. A device that takes the buffer for a direct encode gets the wider
/// usage; one that does not still gets the two usages every import needs.
fn query_support(
    context: &VideoContext,
    frame: &BufferFrame,
    format: vk::Format,
) -> Result<ImportSupport, ImportError> {
    let instance = context.instance();
    let physical = context.physical_device();

    // First question: does the device take this format's memory from a
    // DMA-BUF at all? `vkGetPhysicalDeviceExternalBufferProperties` answers
    // before any modifier is considered, so a device that shares no memory
    // with another process is refused for what it is, not for a modifier.
    let buffer_info = vk::PhysicalDeviceExternalBufferInfo::default()
        .usage(vk::BufferUsageFlags::TRANSFER_SRC)
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut buffer_props = vk::ExternalBufferProperties::default();
    // SAFETY: `buffer_info` is a valid, fully initialised struct and
    // `buffer_props` is the matching out parameter.
    unsafe {
        instance.get_physical_device_external_buffer_properties(
            physical,
            &buffer_info,
            &mut buffer_props,
        );
    }
    let external = buffer_props.external_memory_properties;
    if !external
        .external_memory_features
        .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
        || !external
            .compatible_handle_types
            .contains(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
    {
        return Err(ImportError::UnsupportedExternalMemory {
            fourcc: frame.fourcc,
        });
    }

    let plane_count = modifier_plane_count(instance, physical, format, frame.modifier).ok_or(
        ImportError::UnknownModifier {
            fourcc: frame.fourcc,
            modifier: frame.modifier,
        },
    )?;

    let base = vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::SAMPLED;
    let mut usage = base;
    if context.supports_encode(Codec::H264)
        && importable(
            context,
            frame,
            format,
            base | vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR,
        )
    {
        usage = base | vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR;
    }
    if !importable(context, frame, format, usage) {
        return Err(ImportError::UnsupportedModifier {
            fourcc: frame.fourcc,
            modifier: frame.modifier,
        });
    }
    Ok(ImportSupport {
        fourcc: frame.fourcc,
        modifier: frame.modifier,
        plane_count,
        usage,
    })
}

/// How many planes the device's layout for `modifier` has, or `None` when the
/// device does not list the modifier for `format` at all.
fn modifier_plane_count(
    instance: &pf_ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
    modifier: u64,
) -> Option<u32> {
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut props = vk::FormatProperties2::default().push(&mut list);
    // SAFETY: `props` carries a valid `DrmFormatModifierPropertiesListEXT` and
    // `physical` belongs to `instance`.
    unsafe {
        instance.get_physical_device_format_properties2(physical, format, &mut props);
    }
    let count = list.drm_format_modifier_count as usize;
    if count == 0 {
        return None;
    }
    let mut entries = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
        .drm_format_modifier_properties(&mut entries);
    let mut props = vk::FormatProperties2::default().push(&mut list);
    // SAFETY: as above; `entries` has room for `count`.
    unsafe {
        instance.get_physical_device_format_properties2(physical, format, &mut props);
    }
    let count = list.drm_format_modifier_count as usize;
    entries
        .iter()
        .take(count)
        .find(|entry| entry.drm_format_modifier == modifier)
        .map(|entry| entry.drm_format_modifier_plane_count)
}

/// Whether the device can import this frame with `usage`, at its size.
fn importable(
    context: &VideoContext,
    frame: &BufferFrame,
    format: vk::Format,
    usage: vk::ImageUsageFlags,
) -> bool {
    let instance = context.instance();
    let physical = context.physical_device();

    let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut drm = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(frame.modifier)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let mut info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(usage)
        .push(&mut external)
        .push(&mut drm);

    // A video usage is only valid when the query names the profile it is for.
    let mut h264 = vk::VideoEncodeH264ProfileInfoKHR::default()
        .std_profile_idc(vk::native::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_MAIN);
    let profile = vk::VideoProfileInfoKHR::default()
        .video_codec_operation(vk::VideoCodecOperationFlagsKHR::ENCODE_H264)
        .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
        .luma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
        .chroma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
        .push(&mut h264);
    let profiles = std::slice::from_ref(&profile);
    let mut profile_list = vk::VideoProfileListInfoKHR::default().profiles(profiles);
    if usage.contains(vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR) {
        info = info.push(&mut profile_list);
    }

    let mut external_props = vk::ExternalImageFormatProperties::default();
    let mut props = vk::ImageFormatProperties2::default().push(&mut external_props);
    // SAFETY: `info` and its `pNext` chain outlive the call, and `props` names
    // a valid `ExternalImageFormatProperties`.
    let result = unsafe {
        instance.get_physical_device_image_format_properties2(physical, &info, &mut props)
    };
    if result.is_err() {
        return false;
    }
    let properties = props.image_format_properties;
    properties.max_extent.width >= frame.width
        && properties.max_extent.height >= frame.height
        && properties.max_mip_levels >= 1
        && properties.max_array_layers >= 1
        && external_props
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
}

/// Create the image and import the DMA-BUF into dedicated memory.
fn create_imported_image(
    context: &VideoContext,
    frame: &BufferFrame,
    plan: &ImportPlan,
    fd: &OwnedFd,
) -> Result<ImportedWindow, ImportError> {
    let device = context.device();

    let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(plan.modifier)
        .plane_layouts(&plan.layouts);
    let mut external = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(plan.format)
        .extent(vk::Extent3D {
            width: frame.width,
            height: frame.height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(plan.usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push(&mut external)
        .push(&mut explicit);

    let mut h264 = vk::VideoEncodeH264ProfileInfoKHR::default()
        .std_profile_idc(vk::native::StdVideoH264ProfileIdc_STD_VIDEO_H264_PROFILE_IDC_MAIN);
    let profile = vk::VideoProfileInfoKHR::default()
        .video_codec_operation(vk::VideoCodecOperationFlagsKHR::ENCODE_H264)
        .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
        .luma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
        .chroma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
        .push(&mut h264);
    let profiles = std::slice::from_ref(&profile);
    let mut profile_list = vk::VideoProfileListInfoKHR::default().profiles(profiles);
    if plan
        .usage
        .contains(vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR)
    {
        info = info.push(&mut profile_list);
    }

    // Counted immediately before the call, not at function entry: the counter
    // answers "was vkCreateImage attempted", which is the claim the fence tests
    // make. A refusal that returns before this line must not move it.
    #[cfg(test)]
    IMAGE_CREATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    // SAFETY: every `pNext` struct above is alive until `create_image` returns.
    let image =
        unsafe { device.create_image(&info, None) }.map_err(|error| ImportError::Vulkan {
            call: "vkCreateImage",
            error: error.to_string(),
        })?;

    let memory = match bind_imported_memory(context, image, fd) {
        Ok(memory) => memory,
        Err(error) => {
            // SAFETY: the image exists and owns nothing else yet.
            unsafe { device.destroy_image(image, None) };
            return Err(error);
        }
    };

    tracing::debug!(
        window = frame.window,
        seq = frame.seq,
        width = frame.width,
        height = frame.height,
        fourcc = format_args!("{:#010x}", frame.fourcc),
        modifier = format_args!("{:#018x}", frame.modifier),
        format = ?plan.format,
        usage = ?plan.usage,
        planes = plan.plane_count,
        "imported compositor frame"
    );

    Ok(ImportedWindow {
        window: frame.window,
        seq: frame.seq,
        width: frame.width,
        height: frame.height,
        fourcc: frame.fourcc,
        modifier: frame.modifier,
        image,
        format: plan.format,
        context: context.clone(),
        memory,
    })
}

/// Give `image` dedicated external memory imported from `fd`.
///
/// The memory is `DEDICATED_ONLY` in the sense Vulkan means it: one allocation
/// for one image (`VkMemoryDedicatedAllocateInfo`), imported with
/// `VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT`. The fd is duplicated for
/// Vulkan, which takes ownership of the duplicate; the caller keeps its own.
fn bind_imported_memory(
    context: &VideoContext,
    image: vk::Image,
    fd: &OwnedFd,
) -> Result<vk::DeviceMemory, ImportError> {
    let device = context.device();
    // SAFETY: `image` is a live image of `device`.
    let requirements = unsafe { device.get_image_memory_requirements(image) };
    let handle = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;

    let fd_fn = pf_ash::khr::external_memory_fd::Device::load(context.instance(), device);
    let mut fd_props = vk::MemoryFdPropertiesKHR::default();
    // SAFETY: `fd` is a DMA-BUF descriptor and `fd_props` is a valid out
    // parameter.
    unsafe { fd_fn.get_memory_fd_properties(handle, fd.as_raw_fd(), &mut fd_props) }.map_err(
        |error| ImportError::Vulkan {
            call: "vkGetMemoryFdPropertiesKHR",
            error: error.to_string(),
        },
    )?;

    let type_index = context
        .find_memory_type(
            requirements.memory_type_bits & fd_props.memory_type_bits,
            vk::MemoryPropertyFlags::empty(),
        )
        .ok_or(ImportError::NoMemoryType)?;

    // Vulkan owns the descriptor it is given once the import is attempted.
    // Duplicate so the caller's plane descriptor stays open. On failure the
    // duplicate is deliberately not closed: the spec gives it back, but at
    // least one driver closes it anyway, and a leaked fd is better than
    // closing whatever file took its number.
    let duplicate = fd.try_clone().map_err(|error| ImportError::Vulkan {
        call: "dup",
        error: error.to_string(),
    })?;
    let raw = duplicate.as_raw_fd();
    std::mem::forget(duplicate);

    let mut import = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(handle)
        .fd(raw);
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let info = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(type_index)
        .push(&mut import)
        .push(&mut dedicated);
    // SAFETY: the fd is a duplicate Vulkan now owns, and both `pNext` structs
    // are alive for the call.
    let memory =
        unsafe { device.allocate_memory(&info, None) }.map_err(|error| ImportError::Vulkan {
            call: "vkAllocateMemory",
            error: error.to_string(),
        })?;

    // SAFETY: `memory` was created for `image` and `offset` 0; the image has no
    // other binding.
    if let Err(error) = unsafe { device.bind_image_memory(image, memory, 0) } {
        // SAFETY: the memory was allocated and is not bound.
        unsafe { device.free_memory(memory, None) };
        // The duplicate handed to Vulkan above is deliberately not closed; see
        // the comment there. Count it so the leak is not invisible: a driver
        // that fails this call on every frame would otherwise leak one fd per
        // attempt with nothing but the error line to show for it.
        let leaked = LEAKED_PLANE_FDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        tracing::warn!(
            call = "vkBindImageMemory",
            leaked_plane_fds = leaked,
            "binding imported DMA-BUF memory failed; the duplicated plane fd is leaked by design"
        );
        return Err(ImportError::Vulkan {
            call: "vkBindImageMemory",
            error: error.to_string(),
        });
    }
    Ok(memory)
}

/// How many duplicated plane fds this process deliberately leaked after a
/// failed `vkBindImageMemory`.
///
/// Diagnostics only: the descriptors cannot be closed safely because at least
/// one driver takes ownership before failing, so the count is what makes the
/// leak observable. It never decreases.
static LEAKED_PLANE_FDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Counts `vkCreateImage` attempts so the refusal and fence tests can prove
/// that a refused frame never reaches the creation call.
#[cfg(test)]
static IMAGE_CREATIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Serialises the GPU tests that create images.
///
/// `IMAGE_CREATIONS` is process-global and one of them asserts on it, so a
/// second test creating an image concurrently would make the counter
/// meaningless.
#[cfg(test)]
static IMAGE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::window_ipc::BufferPlane;
    use std::os::fd::{AsRawFd, FromRawFd};

    fn frame(fourcc: u32, modifier: u64, planes: usize) -> BufferFrame {
        BufferFrame {
            window: 1,
            seq: 1,
            width: 64,
            height: 64,
            fourcc,
            modifier,
            planes: (0..planes)
                .map(|i| BufferPlane {
                    offset: i as u32 * 4096,
                    stride: 256,
                })
                .collect(),
        }
    }

    #[test]
    fn a_bgra_buffer_maps_to_a_supported_vk_format() {
        assert_eq!(
            format_for_fourcc(drm_format::ARGB8888),
            Some(vk::Format::B8G8R8A8_UNORM)
        );
        assert_eq!(
            format_for_fourcc(drm_format::XRGB8888),
            Some(vk::Format::B8G8R8A8_UNORM)
        );
        assert_eq!(
            format_for_fourcc(drm_format::ABGR8888),
            Some(vk::Format::R8G8B8A8_UNORM)
        );
        assert_eq!(
            format_for_fourcc(drm_format::XBGR8888),
            Some(vk::Format::R8G8B8A8_UNORM)
        );
    }

    #[test]
    fn a_frame_without_a_sync_fd_is_refused() {
        let frame = frame(drm_format::ARGB8888, DRM_FORMAT_MOD_LINEAR, 1);
        assert_eq!(
            check_descriptors(&frame, 1),
            Err(ImportError::MissingSyncFd { planes: 1, fds: 1 })
        );
        assert_eq!(
            check_descriptors(&frame, 2),
            Ok(()),
            "one plane fd and one sync fd"
        );
    }

    #[test]
    fn an_unsignalled_fence_refuses_before_the_image_is_used() {
        use std::io::Write;
        use std::time::{Duration, Instant};

        let (reader, mut writer) = std::io::pipe().expect("a pipe stands in for a sync fd");
        let fence = OwnedFd::from(reader);

        // Nothing has signalled it: the wait times out with a typed refusal.
        assert_eq!(
            wait_for_fence(&fence, Duration::from_millis(20)),
            Err(ImportError::FenceTimeout { timeout_ms: 20 }),
            "an unsignalled fence must not be treated as complete"
        );

        // A write is the pipe's signal; the wait then succeeds. A delayed
        // signal must also succeed (the timeout is on the wait, not the pipe).
        writer.write_all(&[1]).expect("signal the fence");
        assert_eq!(wait_for_fence(&fence, Duration::from_secs(1)), Ok(()));

        let (reader, mut writer) = std::io::pipe().expect("a second pipe");
        let delayed = OwnedFd::from(reader);
        let started = Instant::now();
        let signal = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            writer.write_all(&[1]).expect("signal the delayed fence");
        });
        assert_eq!(wait_for_fence(&delayed, Duration::from_secs(1)), Ok(()));
        assert!(
            started.elapsed() >= Duration::from_millis(20),
            "the wait followed the fence instead of accepting it immediately"
        );
        signal.join().expect("the signaller ran");
    }

    /// The production entry point refuses an unsignalled fence before it looks
    /// at the plane or the device: a real `VideoContext` is present, but the
    /// frame's plane fd is not even a DMA-BUF, so reaching Vulkan would fail
    /// differently. The fence timeout is the only possible answer.
    #[test]
    #[ignore = "needs the host GPU for a VideoContext"]
    fn an_unsignalled_fence_refuses_the_import_before_vulkan() {
        let context = pixelforge::VideoContextBuilder::new()
            .app_name("neshub-fence-test")
            .build()
            .expect("a Vulkan device");
        let frame = frame(drm_format::ARGB8888, DRM_FORMAT_MOD_LINEAR, 1);
        let plane = OwnedFd::from(std::fs::File::open("/dev/null").expect("a descriptor"));
        let (reader, _writer) = std::io::pipe().expect("a pipe stands in for a sync fd");
        let fds = vec![plane, OwnedFd::from(reader)];

        assert_eq!(
            import_window_frame(&context, &frame, &fds).err(),
            Some(ImportError::FenceTimeout {
                timeout_ms: FENCE_TIMEOUT.as_millis() as u64
            }),
            "an unsignalled fence refuses before any plane or device work"
        );
    }

    /// The production importer, a real DMA-BUF, and a fence the test holds
    /// unsignalled: no image may exist until the fence signals.
    ///
    /// The pipe-only test above proves the wait's semantics; this one proves
    /// the ordering of `import_window_frame` itself. The buffer is a real
    /// DMA-BUF from pixelforge's exported input allocation, laid out the way a
    /// compositor's committed buffer is, and the sync fd is a pipe the test has
    /// not written to. A regression that created the image before the fence
    /// would create one here and be caught by `IMAGE_CREATIONS`.
    #[test]
    #[ignore = "needs the host GPU and DMA-BUF import"]
    fn an_unsignalled_dmabuf_fence_creates_no_image_until_it_signals() {
        use std::io::Write;

        // `IMAGE_CREATIONS` is process-global and the one-frame encode test
        // below creates images too. Serialise the image-creating tests so the
        // counter means this test's work and nothing else's.
        let _images = IMAGE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        use pixelforge::{
            Codec, ColorSpec, ConversionPreference, EncodeConfig, Encoder, RgbFormat, RgbSource,
            Source, VideoContextBuilder,
        };

        let context = VideoContextBuilder::new()
            .app_name("neshub-production-fence-test")
            .require_encode(Codec::H264)
            .build()
            .expect("a Vulkan device with H.264 encode");
        let (width, height) = (320u32, 256u32);
        let config = EncodeConfig::h264(width, height)
            .with_source(Source::Rgb(RgbSource::new(
                RgbFormat::BGRA,
                ColorSpec::Srgb,
            )))
            .with_conversion(ConversionPreference::Shader);
        let encoder = Encoder::new(context.clone(), config).expect("create the encoder");
        let formats = encoder
            .dmabuf_format()
            .expect("the encoder accepts DMA-BUF input");
        let modifiers: Vec<u64> = formats
            .modifiers
            .iter()
            .filter(|m| m.exportable && m.zero_copy)
            .map(|m| m.modifier)
            .collect();
        assert!(
            !modifiers.is_empty(),
            "no exportable zero-copy modifier: {:?}",
            formats.modifiers
        );
        // Held until the end: the exported plane fds are duplicates, but the
        // allocation owns the producer side for the whole test.
        let _allocated = encoder
            .allocate_input(&modifiers)
            .expect("allocate a DMA-BUF input");
        let exported = _allocated.export().expect("export the DMA-BUF");

        let frame = BufferFrame {
            window: 1,
            seq: 1,
            width: exported.width,
            height: exported.height,
            fourcc: exported.format,
            modifier: exported.modifier,
            planes: exported
                .planes
                .iter()
                .map(|plane| BufferPlane {
                    offset: plane.offset as u32,
                    stride: plane.stride as u32,
                })
                .collect(),
        };
        let mut fds: Vec<OwnedFd> = exported
            .planes
            .iter()
            .map(|_| exported.fd.try_clone().expect("duplicate the DMA-BUF fd"))
            .collect();

        // The mandatory sync fd, deliberately unsignalled: a pipe the test
        // controls, not the buffer's own (already signalled) read fence.
        let (reader, mut writer) = std::io::pipe().expect("a pipe stands in for a sync fd");
        fds.push(OwnedFd::from(reader));

        let before = IMAGE_CREATIONS.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            import_window_frame(&context, &frame, &fds).err(),
            Some(ImportError::FenceTimeout {
                timeout_ms: FENCE_TIMEOUT.as_millis() as u64
            }),
            "the production importer must refuse an unsignalled fence"
        );
        assert_eq!(
            IMAGE_CREATIONS.load(std::sync::atomic::Ordering::Relaxed),
            before,
            "no image may be created for an unsignalled fence"
        );

        writer.write_all(&[1]).expect("signal the fence");
        let imported =
            import_window_frame(&context, &frame, &fds).expect("the signalled frame imports");
        assert_eq!(imported.width, exported.width);
        assert_eq!(imported.height, exported.height);
        assert_eq!(
            IMAGE_CREATIONS.load(std::sync::atomic::Ordering::Relaxed),
            before + 1,
            "exactly one image exists for the signalled frame"
        );
    }

    #[test]
    fn an_unknown_fourcc_is_refused() {
        let frame = frame(0xDEAD_BEEF, DRM_FORMAT_MOD_LINEAR, 1);
        assert_eq!(
            plan_import(&frame, None).err(),
            Some(ImportError::UnknownFourcc {
                fourcc: 0xDEAD_BEEF
            })
        );
    }

    #[test]
    fn an_invalid_modifier_is_refused() {
        let frame = frame(drm_format::ARGB8888, DRM_FORMAT_MOD_INVALID, 1);
        assert_eq!(
            plan_import(&frame, None).err(),
            Some(ImportError::UnknownModifier {
                fourcc: drm_format::ARGB8888,
                modifier: DRM_FORMAT_MOD_INVALID
            })
        );
        assert_eq!(DRM_FORMAT_MOD_INVALID, 0x00FF_FFFF_FFFF_FFFF);
    }

    #[test]
    fn an_unsupported_modifier_is_refused_before_image_creation() {
        // The counter is process-global; hold the same lock the GPU tests use
        // so `--include-ignored` cannot see another test's creation.
        let _images = IMAGE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let modifier = 0x00FF_0000_0000_0001;
        let frame = frame(drm_format::ARGB8888, modifier, 1);
        let linear = ImportSupport {
            fourcc: drm_format::ARGB8888,
            modifier: DRM_FORMAT_MOD_LINEAR,
            plane_count: 1,
            usage: vk::ImageUsageFlags::TRANSFER_SRC,
        };
        let before = IMAGE_CREATIONS.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            plan_import(&frame, Some(&linear)).err(),
            Some(ImportError::UnsupportedModifier {
                fourcc: drm_format::ARGB8888,
                modifier
            })
        );
        assert_eq!(
            IMAGE_CREATIONS.load(std::sync::atomic::Ordering::Relaxed),
            before,
            "a refused modifier must not create an image"
        );
    }

    /// Encode one frame from a real compositor-style DMA-BUF.
    ///
    /// The buffer is a real DMA-BUF with a real plane layout; the frame is the
    /// wire's `BufferFrame` shape and the descriptors are exactly what nescope
    /// sends (one per plane, then the read fence). The importer builds the
    /// image, and pixelforge encodes one packet from it. A device without
    /// DMA-BUF import does not silently pass: the test fails and prints the
    /// error, because the point of the test is the hardware path.
    #[test]
    #[ignore = "needs the host GPU"]
    fn a_window_dmabuf_encodes_one_frame() {
        // Serialise with the fence test: both create images and one of them
        // asserts on the process-global `IMAGE_CREATIONS`.
        let _images = IMAGE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        use nesprotocol::v4::window_ipc::BufferPlane;
        use pixelforge::{
            Codec, ColorSpec, ConversionPreference, EncodeConfig, Encoder, Frame, Handoff,
            RgbFormat, RgbSource, Source, SourceImage, VideoContextBuilder,
        };

        let context = match VideoContextBuilder::new()
            .app_name("neshub-compositor-import-test")
            .require_encode(Codec::H264)
            .build()
        {
            Ok(context) => context,
            Err(error) => panic!("no H.264 encoder on this host: {error}"),
        };
        assert!(
            context.supports_encode(Codec::H264),
            "the device reports no H.264 encode"
        );

        let (width, height) = (320u32, 256u32);
        let config = EncodeConfig::h264(width, height)
            .with_source(Source::Rgb(RgbSource::new(
                RgbFormat::BGRA,
                ColorSpec::Srgb,
            )))
            .with_conversion(ConversionPreference::Shader);
        let mut encoder = Encoder::new(context.clone(), config).expect("create encoder");
        assert_eq!(
            encoder.conversion(),
            pixelforge::Conversion::Shader,
            "the test needs the GPU colour converter, not an RGB-input encode"
        );

        let formats = encoder
            .dmabuf_format()
            .expect("the encoder accepts DMA-BUF input");
        assert_eq!(
            formats.format,
            drm_format::ARGB8888,
            "a BGRA encoder source imports as ARGB8888"
        );
        let modifiers: Vec<u64> = formats
            .modifiers
            .iter()
            .filter(|m| m.exportable && m.zero_copy)
            .map(|m| m.modifier)
            .collect();
        assert!(
            !modifiers.is_empty(),
            "no exportable zero-copy modifier: {:?}",
            formats.modifiers
        );
        let allocated = encoder
            .allocate_input(&modifiers)
            .expect("allocate a DMA-BUF input");
        let exported = allocated.export().expect("export the DMA-BUF");

        let sync = export_read_fence(exported.fd.as_raw_fd())
            .expect("the allocated DMA-BUF exports a read fence");

        let frame = BufferFrame {
            window: 1,
            seq: 1,
            width: exported.width,
            height: exported.height,
            fourcc: exported.format,
            modifier: exported.modifier,
            planes: exported
                .planes
                .iter()
                .map(|plane| BufferPlane {
                    offset: plane.offset as u32,
                    stride: plane.stride as u32,
                })
                .collect(),
        };
        let mut fds: Vec<OwnedFd> = exported
            .planes
            .iter()
            .map(|_| exported.fd.try_clone().expect("duplicate the DMA-BUF fd"))
            .collect();
        fds.push(sync);

        // The hub waits on the fence before importing. It is already signalled
        // for a buffer nothing has written, but a fence that never signals is
        // exactly the failure the wire's mandatory sync fd exists to expose.
        let sync_fd = fds.last().expect("sync fd");
        wait_readable(sync_fd.as_raw_fd(), std::time::Duration::from_secs(5))
            .expect("the frame's read fence signals");

        let imported = import_window_frame(&context, &frame, &fds).expect("import the frame");
        assert_eq!(imported.width, width);
        assert_eq!(imported.height, height);
        assert_eq!(imported.format, vk::Format::B8G8R8A8_UNORM);
        println!(
            "imported {}x{} fourcc {:#010x} modifier {:#018x} as {:?}",
            imported.width, imported.height, imported.fourcc, imported.modifier, imported.format
        );

        let source = SourceImage::new(&context, imported.image, Handoff::External)
            .expect("wrap the imported image as a source");
        // The fence travels with the frame into the encode. pixelforge takes
        // ownership, so the descriptor list is finished with it here.
        let fence = fds.pop().expect("the sync fd is last");
        let future = encoder
            .submit(Frame::image(&source).wait_sync_file(fence))
            .expect("submit the imported frame");
        let packet = pollster::block_on(future).expect("encode one packet");
        assert!(
            !packet.data.is_empty(),
            "the encoder returned an empty packet"
        );
        println!(
            "encoded one packet: {} bytes, {:?}",
            packet.data.len(),
            packet.frame_type
        );
    }

    /// `struct dma_buf_export_sync_file` from `linux/dma-buf.h`.
    #[repr(C)]
    struct DmaBufExportSyncFile {
        flags: u32,
        fd: i32,
    }

    const DMA_BUF_SYNC_READ: u32 = 1 << 0;
    /// `_IOWR('b', 2, struct dma_buf_export_sync_file)`, 8 bytes.
    const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong = 0xC008_6202;

    /// Export one read fence from a DMA-BUF, as nescope does before sending a
    /// frame. `ENOENT` means the buffer has no reservation to wait on.
    fn export_read_fence(fd: std::os::fd::RawFd) -> std::io::Result<OwnedFd> {
        let mut request = DmaBufExportSyncFile {
            flags: DMA_BUF_SYNC_READ,
            fd: -1,
        };
        // SAFETY: `request` is a live struct of the kernel's layout and `fd` is
        // an open DMA-BUF descriptor. On success the kernel installed a new
        // descriptor and wrote its number into `request.fd`.
        let result = unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE as _, &mut request) };
        if result < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if request.fd < 0 {
            return Err(std::io::Error::other(
                "export reported success without a fd",
            ));
        }
        // SAFETY: the kernel created this descriptor for this call and nothing
        // else in the process owns it yet.
        Ok(unsafe { OwnedFd::from_raw_fd(request.fd) })
    }

    /// Poll `fd` until it is readable, or the timeout expires.
    fn wait_readable(fd: std::os::fd::RawFd, timeout: std::time::Duration) -> std::io::Result<()> {
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid `pollfd` for the duration of the call.
        let result = unsafe { libc::poll(&mut poll, 1, timeout.as_millis() as libc::c_int) };
        match result {
            0 => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the sync fd did not signal",
            )),
            n if n > 0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }
}
