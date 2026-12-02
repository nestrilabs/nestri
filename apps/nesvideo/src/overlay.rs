//! The debug overlay, on the host side of `nesrecon::Overlay`.
//!
//! `nesrecon` owns the present call (decision 0039) and invokes this inside
//! it, so the overlay draws over the reconstructed frame without the app ever
//! touching present timing. What draws is `nespaint` (0069): a scene of quads
//! and glyphs recorded into the command buffer that is already open, on the
//! device the decoder shares — no second present, no second toolkit.

use anyhow::Result;
use ash::vk;
use nespaint::{Gpu, Painter, Scene, Text};

pub struct PaintOverlay {
    /// Built on first use for the swapchain's format, and rebuilt if a
    /// recreate changes it — a pipeline is only valid for the format it was
    /// made for.
    painter: Option<(Painter, vk::Format)>,
    /// The overlay's glyphs. Lives here so the atlas outlives any one frame.
    pub text: Text,
    /// This frame's scene and scale, or `None` to draw nothing.
    frame: Option<(Scene, f32)>,
}

impl PaintOverlay {
    pub fn new() -> Self {
        Self {
            painter: None,
            text: Text::geist(),
            frame: None,
        }
    }

    /// Hand this frame's scene over. `None` hides the overlay for the frame
    /// without tearing anything down.
    pub fn set_frame(&mut self, frame: Option<(Scene, f32)>) {
        self.frame = frame;
    }

    /// # Safety
    /// Nothing this overlay recorded may still be executing on `device`.
    pub unsafe fn destroy(&mut self, device: &ash::Device) {
        if let Some((p, _)) = self.painter.take() {
            unsafe { p.destroy(device) };
        }
    }
}

impl nesrecon::Overlay for PaintOverlay {
    fn prepare(&mut self, ctx: &nesrecon::VkCtx) -> Result<()> {
        let Some((scene, _)) = &self.frame else {
            return Ok(());
        };
        let gpu = Gpu {
            instance: &ctx.instance,
            pdevice: ctx.pdevice,
            device: &ctx.device,
        };
        let format = ctx.swapchain_format;
        if self.painter.as_ref().is_some_and(|(_, f)| *f != format) {
            // SAFETY: `prepare` runs before this frame records, after the last
            // frame's fence — the same point the old painter re-uploaded at.
            unsafe {
                ctx.wait_idle()?;
                if let Some((p, _)) = self.painter.take() {
                    p.destroy(&ctx.device);
                }
            }
        }
        if self.painter.is_none() {
            self.painter = Some((Painter::new(gpu, format)?, format));
        }
        let (painter, _) = self.painter.as_mut().unwrap();
        painter.upload(gpu, scene, Some(&self.text.atlas), None)
    }

    fn draw(
        &mut self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        view: vk::ImageView,
        extent: vk::Extent2D,
        format: vk::Format,
    ) -> Result<()> {
        let Some((_, scale)) = self.frame.take() else {
            return Ok(());
        };
        let Some((painter, built_for)) = &self.painter else {
            return Ok(());
        };
        if *built_for != format {
            // `prepare` saw a different format; the next frame rebuilds.
            return Ok(());
        }

        // LOAD, never CLEAR — the reconstructed frame is already in this image.
        let color_attachments = [vk::RenderingAttachmentInfo::default()
            .image_view(view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::LOAD)
            .store_op(vk::AttachmentStoreOp::STORE)];
        let rendering_info = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent,
            })
            .layer_count(1)
            .color_attachments(&color_attachments);

        unsafe {
            device.cmd_begin_rendering(cmd, &rendering_info);
            painter.record(device, cmd, extent, scale);
            device.cmd_end_rendering(cmd);
        }
        Ok(())
    }
}
