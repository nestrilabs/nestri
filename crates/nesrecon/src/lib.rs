//! # nesrecon — the client reconstruction SDK
//!
//! Decode, reconstruction and present timing, as **one** boundary. See
//! decision 0039: *"give me a stream and a surface, I give you frames on a
//! clock."* A caller that presents frames itself takes the latency accounting
//! out of the SDK, which is the non-deterministic behaviour 0039 exists to
//! prevent — so the swapchain lives in here, not in the app.
//!
//! Two seams are deliberately left for the host application, and neither of
//! them is the present call:
//!
//! - [`PresentSurface`] — the app owns the window; we own the surface built
//!   from it. Keeps every windowing library out of this crate.
//! - [`Overlay`] — the app draws over the reconstructed frame (debug UI) in a
//!   callback we invoke inside our own present path.
//!
//! Per 0037's 2026-08-28 amend, the reconstruction chain's input is
//! *"an image at internal resolution"*, not *"decoder output"*. Generations 2
//! and 3 are producers for generation 1, so nothing in the pass chain may
//! assume the frame came from the decoder.

mod decode;
mod vulkan;

use anyhow::Result;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

pub use decode::video::{Delivery, FrameCounts, SharedVulkanDevice, VideoCodec};
pub use decode::video::{decodes, encode_pyro_unit};
pub use decode::{VideoDecodeHandle, codec_from_u8, spawn_video_decode};
pub use nesmedia::{StreamColour, colour_of, pyrowave_stream};
pub use vulkan::VkCtx;
pub use vulkan::cursor::{CursorImage, CursorState};
pub use vulkan::passes::{PassConfig, PassType, PostProcessPass};
pub use vulkan::postprocess::PostProcessChain;
pub use vulkan::readback::{FrameDump, SignalStats, pq_to_nits};
pub use vulkan::yuv_convert::{ColourRange, ColourSpace, SampleLayout};

/// How bright a stream's picture actually goes.
///
/// PQ encodes absolute luminance over a range up to 10000 nits, and a
/// compositor handed PQ content with nothing else to go on has to assume the
/// whole of it. It then tone maps that range onto the display, compressing
/// contrast and lifting black for a picture that may never leave the first few
/// hundred nits. Saying what the content really is turns that guess into a
/// fact.
///
/// The numbers come from the host, which knows them because it is the one that
/// told the game how bright to render. Luminances are in nits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HdrMetadata {
    /// Darkest and brightest the content was mastered for.
    pub min_luminance: f32,
    pub max_luminance: f32,
    /// Brightest single pixel, and brightest frame average, in the content.
    pub max_content_light_level: f32,
    pub max_frame_average_light_level: f32,
}

impl HdrMetadata {
    /// Whether this says anything worth sending.
    ///
    /// All-zero is what arrives before the host has said anything, and a range
    /// that does not go upwards describes nothing. Either would be worse than
    /// silence: a compositor reading a zero peak has to fall back to the same
    /// assumption, having been told a falsehood on the way.
    pub fn is_usable(&self) -> bool {
        self.max_luminance > self.min_luminance && self.max_luminance > 0.0
    }
}

/// A window this crate can build a Vulkan surface on and read a size from.
///
/// This is the whole of our windowing requirement. `winit` is the app's
/// dependency, not ours — implement this for whatever the host uses.
pub trait PresentSurface: HasDisplayHandle + HasWindowHandle {
    /// Current drawable size in physical pixels.
    fn size(&self) -> (u32, u32);

    /// Called immediately before we present, and nowhere else.
    ///
    /// This is on the trait because it is a latency hook: winit's
    /// `pre_present_notify` lets the compositor account for the frame we are
    /// about to hand it. A host that has no such hook implements it as a no-op.
    fn pre_present_notify(&self) {}

    /// Ask the host to schedule another frame.
    fn request_redraw(&self);
}

impl<T: PresentSurface + ?Sized> PresentSurface for std::sync::Arc<T> {
    fn size(&self) -> (u32, u32) {
        (**self).size()
    }
    fn pre_present_notify(&self) {
        (**self).pre_present_notify();
    }
    fn request_redraw(&self) {
        (**self).request_redraw();
    }
}

/// Something that draws over the reconstructed frame before it is presented.
///
/// Invoked inside the present path with the swapchain image view already
/// transitioned to `COLOR_ATTACHMENT_OPTIMAL` and the reconstructed frame
/// already written to it. The implementation begins and ends its own dynamic
/// rendering pass, and must use `LOAD` rather than `CLEAR`.
///
/// This exists so a debug overlay does not require the app to own the present
/// call. It is not a compositing feature.
pub trait Overlay {
    /// Any upload the overlay needs before the frame is recorded — egui's font
    /// atlas is the reason this exists.
    ///
    /// Taking `&VkCtx` here is the one wart in this boundary: it hands the host
    /// more of our Vulkan state than an SDK should. It is tolerable because an
    /// overlay is developer tooling and because the thing 0039 actually protects
    /// — the present call and its timing — never leaves this crate. Narrow it to
    /// an upload-only handle before anyone outside ships against it.
    fn prepare(&mut self, ctx: &VkCtx) -> Result<()> {
        let _ = ctx;
        Ok(())
    }

    fn draw(
        &mut self,
        device: &ash::Device,
        cmd: ash::vk::CommandBuffer,
        view: ash::vk::ImageView,
        extent: ash::vk::Extent2D,
        format: ash::vk::Format,
    ) -> Result<()>;
}

pub use vulkan::renderer::{Reconstructor, RenderPhases};

/// Vulkan helpers an [`Overlay`] implementation needs to build its own
/// pipelines and upload its own textures.
///
/// Carries the same caveat as [`Overlay::prepare`]: this is host-tooling
/// support, not SDK surface, and it should shrink rather than grow.
pub mod gpu {
    pub use crate::vulkan::{
        allocate_command_buffer, begin_command_buffer, create_buffer, create_image,
        create_image_view, create_shader_module, end_command_buffer, submit_and_wait,
    };
}

#[cfg(test)]
mod hdr_metadata_tests {
    use super::HdrMetadata;

    fn plausible() -> HdrMetadata {
        HdrMetadata {
            min_luminance: 0.005,
            max_luminance: 1000.0,
            max_content_light_level: 1000.0,
            max_frame_average_light_level: 600.0,
        }
    }

    #[test]
    fn an_ordinary_declaration_is_usable() {
        assert!(plausible().is_usable());
    }

    /// All-zero is what arrives before the host has said anything. Sending it
    /// would tell the compositor a falsehood and still leave it guessing.
    #[test]
    fn nothing_said_yet_is_not_a_declaration() {
        assert!(
            !HdrMetadata {
                min_luminance: 0.0,
                max_luminance: 0.0,
                max_content_light_level: 0.0,
                max_frame_average_light_level: 0.0,
            }
            .is_usable()
        );
    }

    /// A range that does not go upwards describes nothing, and it is the shape
    /// that makes KWin raise a protocol error at the client that sent it.
    #[test]
    fn a_range_that_does_not_go_upwards_is_not_sent() {
        assert!(
            !HdrMetadata {
                min_luminance: 900.0,
                max_luminance: 100.0,
                ..plausible()
            }
            .is_usable()
        );
    }
}
