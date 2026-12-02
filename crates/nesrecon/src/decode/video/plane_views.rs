//! Per-plane views of the decoder's own pictures, cached per image.
//!
//! pixelforge hands out one multi-planar NV12 image
//! (`G8_B8R8_2PLANE_420_UNORM`), or P010 for ten-bit streams. The renderer's
//! convert pass wants two ordinary single-component textures: full-resolution
//! luma (`R8`, or `R10X6` at ten bits) and half-resolution interleaved chroma
//! (`R8G8`, or `R10X6G10X6`). A view with a plane aspect and that plane's
//! compatible single-plane format bridges the two with no copy, no
//! `VkSamplerYcbcrConversion` and no shader change — which matters here because
//! nestri's shaders come from naga, whose IR has no combined-image-sampler type
//! and so cannot express a ycbcr sampler at all.
//!
//! Views are keyed on `(generation, image, array_layer)`: the decoder rotates
//! through a handful of images, and on a layered DPB several frames share one
//! image at different layers, so the same few keys come back over and over. The
//! generation is there because a session rebuild destroys the old images once
//! their last frame is dropped, and drivers reuse the handles.

use anyhow::{Context, Result, bail};
use ash::vk::Handle as _;
use ash::vk::{self, TaggedStructure as _};
use pf_ash::vk::Handle as _;
use pixelforge::decoder::DecodedFrame as PfFrame;
use pixelforge::encoder::BitDepth;
use std::collections::HashMap;

/// pixelforge hands back handles from its own ash snapshot. They are the same
/// Vulkan object; only the Rust wrapper differs.
fn legacy_image(image: pf_ash::vk::Image) -> vk::Image {
    vk::Image::from_raw(image.as_raw())
}

/// The single-plane formats compatible with a decoded picture's luma and
/// chroma planes at `depth`.
fn plane_formats(depth: BitDepth) -> Result<(vk::Format, vk::Format)> {
    match depth {
        BitDepth::Eight => Ok((vk::Format::R8_UNORM, vk::Format::R8G8_UNORM)),
        BitDepth::Ten => Ok((
            vk::Format::R10X6_UNORM_PACK16,
            vk::Format::R10X6G10X6_UNORM_2PACK16,
        )),
        other => bail!("Vulkan decode path has no plane views for {other:?}"),
    }
}

pub(crate) struct PlaneViewCache {
    device: ash::Device,
    views: HashMap<(u64, u64, u32), [vk::ImageView; 2]>,
}

impl PlaneViewCache {
    pub fn new(device: ash::Device) -> Self {
        Self {
            device,
            views: HashMap::new(),
        }
    }

    /// The luma and chroma views of `frame`'s picture, created on first sight of
    /// each image and reused thereafter.
    pub fn views(&mut self, frame: &PfFrame) -> Result<[vk::ImageView; 2]> {
        let (luma_format, chroma_format) = plane_formats(frame.bit_depth())?;
        // Both are pixelforge promises about the image, not about this frame, so
        // a stream that trips either one will trip it on the first picture and
        // fall back to VA-API rather than failing mid-playback.
        if !frame.plane_views() {
            anyhow::bail!(
                "decoded pictures do not support plane views (no MUTABLE_FORMAT on this driver)"
            );
        }
        if !frame.sampleable() {
            anyhow::bail!("decoded pictures were not created with SAMPLED usage");
        }

        let key = (
            frame.generation(),
            vk::Handle::as_raw(legacy_image(frame.image())),
            frame.array_layer(),
        );
        if let Some(views) = self.views.get(&key) {
            return Ok(*views);
        }

        let mut made = [vk::ImageView::null(); 2];
        for (i, (aspect, format)) in [
            (vk::ImageAspectFlags::PLANE_0, luma_format),
            (vk::ImageAspectFlags::PLANE_1, chroma_format),
        ]
        .into_iter()
        .enumerate()
        {
            // A view inherits its image's usage unless told otherwise, and a
            // decoded picture's usage includes `VIDEO_DECODE_DST_KHR`, which
            // `R8_UNORM` cannot satisfy — it has no `VIDEO_DECODE_OUTPUT` format
            // feature. Narrowing the view to what it is actually for is what
            // makes it valid. Leaving this out fails only where the frame really
            // is the decoder's DPB image, so it passes on hardware that copies
            // pictures out and then breaks on hardware that does not.
            let mut view_usage =
                vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::SAMPLED);
            made[i] = unsafe {
                self.device.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .push(&mut view_usage)
                        .image(legacy_image(frame.image()))
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: aspect,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: frame.array_layer(),
                            layer_count: 1,
                        }),
                    None,
                )
            }
            .with_context(|| format!("create plane view {i} of decoded picture"))?;
        }

        self.views.insert(key, made);
        Ok(made)
    }

    /// Destroy every cached view. Call before the shared device is destroyed,
    /// and while every frame that was handed out has already been dropped.
    pub fn destroy(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            for views in std::mem::take(&mut self.views).into_values() {
                for view in views {
                    self.device.destroy_image_view(view, None);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ten_bit_planes_use_the_r10x6_formats() {
        assert_eq!(
            plane_formats(BitDepth::Eight).unwrap(),
            (vk::Format::R8_UNORM, vk::Format::R8G8_UNORM)
        );
        assert_eq!(
            plane_formats(BitDepth::Ten).unwrap(),
            (
                vk::Format::R10X6_UNORM_PACK16,
                vk::Format::R10X6G10X6_UNORM_2PACK16
            )
        );
    }
}
