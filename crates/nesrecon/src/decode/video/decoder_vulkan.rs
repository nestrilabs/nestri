use super::plane_views::PlaneViewCache;
use super::{FrameSink, SharedVulkanDevice, VideoCodec, VideoDecoderImpl, VulkanPicture};
use anyhow::Result;
use ash::vk::Handle as _;
use pf_ash::vk::Handle as _;
use pixelforge::{
    decoder::{DecodeConfig, DecodeStatus, Decoder, FramePoll},
    vulkan::VideoContextBuilder,
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// How long `decode` will wait for the picture it just submitted.
///
/// Frames leave pixelforge on its completion thread, so they are never ready the
/// instant `decode` returns; without a wait here, a picture would only be
/// published when the *next* network packet arrived, costing a whole frame-time
/// of latency at 60 Hz.
///
/// The wait has to be bounded rather than a plain block, because a picture is
/// not obliged to produce a frame: with B-pyramid reordering the decoder can
/// legitimately hold one back, and blocking on a frame that is not coming would
/// wedge the decode thread — nothing else feeds it. So this is a ceiling on a
/// wait that normally ends after a millisecond or two, chosen well above a GPU
/// decode and well below anything a viewer would call a stall.
const FRAME_WAIT: Duration = Duration::from_millis(20);

/// How long to sleep between polls while waiting. Short enough not to add
/// meaningfully to the decode's own latency, long enough not to spin.
const POLL_INTERVAL: Duration = Duration::from_micros(200);

/// The Vulkan Video codec for `codec`. PyroWave is not one, and has a
/// decoder of its own.
fn pixelforge_codec(codec: VideoCodec) -> Result<pixelforge::Codec> {
    match codec {
        VideoCodec::H264 => Ok(pixelforge::Codec::H264),
        VideoCodec::H265 => Ok(pixelforge::Codec::H265),
        VideoCodec::AV1 => Ok(pixelforge::Codec::AV1),
        VideoCodec::PyroWave => Err(anyhow::anyhow!("PyroWave is not a Vulkan Video codec")),
    }
}

pub(crate) struct VulkanDecoder {
    decoder: Decoder,
    frame_tx: FrameSink,
    views: PlaneViewCache,
    /// The codec this decoder was built for; needed when a deterministic
    /// device limitation forces a switch to VA-API mid-session.
    codec: VideoCodec,
    /// Presentation timestamp handed to `decode`, one per coded frame fed.
    pts: u64,
    /// Whether the source has been closed. `finish` is not idempotent.
    finished: bool,
}
impl VulkanDecoder {
    /// Create a decoder that shares the renderer's Vulkan device, so decoded
    /// images can be used by the renderer directly.
    pub(crate) fn new(
        frame_tx: FrameSink,
        codec: VideoCodec,
        shared: SharedVulkanDevice,
    ) -> Result<Self> {
        // Adopt the renderer's device rather than creating our own; the context
        // borrows it and destroys neither device nor instance on drop.
        //
        // The unified-image-layouts declaration is a promise about how the
        // renderer created the device, which pixelforge cannot verify and Vulkan
        // cannot be asked. Made only when the renderer actually enabled the
        // extension and both its feature bits; with it, a decoded picture is the
        // decoder's own DPB image in `GENERAL`, without it every picture is first
        // copied into a private image.
        let mut builder = VideoContextBuilder::new()
            .app_name("nestri-video-decode")
            .require_decode(pixelforge_codec(codec)?);
        if shared.unified_image_layouts {
            builder = builder.declare_unified_image_layouts();
        }
        let pf_entry = unsafe { pf_ash::Entry::load()? };
        let pf_instance = unsafe {
            pf_ash::Instance::load(
                pf_entry.static_fn(),
                pf_ash::vk::Instance::from_raw(shared.instance.handle().as_raw()),
            )
        };
        let pf_device = unsafe {
            pf_ash::Device::load(
                pf_instance.fp_v1_0(),
                pf_ash::vk::Device::from_raw(shared.device.handle().as_raw()),
            )
        };
        let pf_pd =
            unsafe { pf_ash::vk::PhysicalDevice::from_raw(shared.physical_device.as_raw()) };

        let context = builder.build_from_existing(pf_entry, pf_instance, pf_pd, pf_device)?;

        tracing::info!(
            "Using Vulkan device for decoding: {}",
            unsafe { std::ffi::CStr::from_ptr(context.device_properties().device_name.as_ptr()) }
                .to_string_lossy()
        );

        // Frame-aligned input (the default): every `decode` call carries exactly
        // one reassembled coded frame off the network, which is the lowest-
        // latency arrangement — nothing is buffered waiting to learn where the
        // frame ended.
        //
        // The consumer family is what puts the renderer's graphics queue in each
        // picture's sharing set, so it can sample the decoder's images with no
        // ownership transfer and no copy. Without it, reading them there is
        // undefined.
        //
        // The output depth covers what the renderer holds rather than what this
        // thread does: a picture crosses the newest-wins hand-off and stays
        // pinned until the render thread's next fence, so up to three can be
        // outstanding — the one being sampled, the one waiting to be, and one
        // retired but not yet released. The default leaves enough spare slots
        // for that, and exceeding it costs a copy rather than correctness.
        // pixelforge builds a decoder per codec; the config must name the
        // stream's codec rather than defaulting to H.264.
        let config = DecodeConfig::new(pixelforge_codec(codec)?)
            .with_consumer_queue_family(shared.graphics_family);

        let decoder = Decoder::new(context, config)?;

        Ok(Self {
            decoder,
            frame_tx,
            views: PlaneViewCache::new(shared.device),
            codec,
            pts: 0,
            finished: false,
        })
    }
}
impl Drop for VulkanDecoder {
    fn drop(&mut self) {
        // Free the plane views while the shared device is still alive. Every
        // frame handed out is already gone: the render thread is joined before
        // the decode thread drops the decoder.
        self.views.destroy();
    }
}
impl VulkanDecoder {
    /// The codec this decoder was built for.
    pub(crate) fn codec(&self) -> VideoCodec {
        self.codec
    }

    /// A sender the caller can use to build a replacement decoder.
    pub(crate) fn frame_tx(&self) -> FrameSink {
        self.frame_tx.clone()
    }

    /// Whether pixelforge rejected the device for this stream's parameters
    /// rather than the frame being bad. AV1 on RADV is the case that matters:
    /// the device passes the extension/profile probe but cannot supply a
    /// coincident DPB, and every keyframe then fails the same way.
    pub(crate) fn is_unsuitable_device(error: &anyhow::Error) -> bool {
        matches!(
            error.downcast_ref::<pixelforge::PixelForgeError>(),
            Some(pixelforge::PixelForgeError::NoSuitableDevice(_))
        )
    }

    /// Hand a decoded picture to the renderer (newest-wins), views and all.
    ///
    /// No copy: the picture crosses as the decoder's own image, and the frame
    /// goes with it so that dropping it on the render side is what releases the
    /// DPB slot. A picture the hand-off displaces is dropped there and then,
    /// which is the newest-wins policy doing exactly the right thing — a frame
    /// the renderer never got to is a frame whose slot should go straight back.
    fn publish(&mut self, frame: pixelforge::decoder::DecodedFrame) -> Result<()> {
        let [y_view, uv_view] = self.views.views(&frame)?;
        self.frame_tx
            .send(super::DecodedFrame::Vulkan(VulkanPicture {
                frame,
                y_view,
                uv_view,
            }));
        Ok(())
    }

    /// Publish every frame the decoder has finished with, without waiting.
    /// Returns how many were published.
    fn drain_ready(&mut self) -> Result<usize> {
        let mut published = 0;
        while let FramePoll::Frame(frame) = self.decoder.try_next_frame()? {
            self.publish(frame)?;
            published += 1;
        }
        Ok(published)
    }
}
impl VideoDecoderImpl for VulkanDecoder {
    fn decode(&mut self, data: &[u8], idr_tx: &mpsc::Sender<()>) -> Result<()> {
        let pts = self.pts;
        self.pts += 1;

        // `decode` submits without waiting for the GPU; the status describes what
        // it did with the data, and only an `Err` is a real fault.
        let status = self.decoder.decode(data, pts)?;
        if status == DecodeStatus::NeedsKeyframe {
            // This unit is gone: nothing can be decoded until a keyframe, so it
            // will never become a frame and must not be counted as one still
            // in the pipeline.
            self.frame_tx.note_discarded();
            // Nothing can be decoded until a keyframe (joining mid-stream or
            // after loss): ask the sender for one and keep feeding. The idr
            // channel has depth 1, so repeated requests coalesce into a single
            // one, and the decoder recovers by itself once an IDR arrives.
            let _ = idr_tx.try_send(());
        }

        let mut published = self.drain_ready()?;

        // Wait out the picture we just submitted rather than leaving it for the
        // next packet's call. Bounded, because reordering may be holding its
        // frame back deliberately — see `FRAME_WAIT`.
        if status == DecodeStatus::Decoded && published == 0 {
            let deadline = Instant::now() + FRAME_WAIT;
            while published == 0 && Instant::now() < deadline {
                std::thread::sleep(POLL_INTERVAL);
                published = self.drain_ready()?;
            }
        }
        Ok(())
    }

    fn drain_one(&mut self) -> Result<bool> {
        // `finish` closes the source and is not idempotent, so it happens once.
        // After it, `next_frame` yields the held pictures one at a time, which
        // is exactly the granularity the hand-off can absorb.
        if !self.finished {
            self.decoder.finish()?;
            self.finished = true;
        }
        match pollster::block_on(self.decoder.next_frame())? {
            Some(frame) => {
                self.publish(frame)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn flush(&mut self) -> Result<()> {
        // End of stream: decodes whatever is still buffered, emits the frames
        // reordering held back, and closes the source. The decoder is dropped or
        // replaced after this, so the source closing for good is what we want.
        //
        // Every picture at once, so this is only safe where nothing downstream
        // is still reading — teardown. `drain_one` is the end-of-stream path.
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.decoder.finish()?;
        while let Some(frame) = pollster::block_on(self.decoder.next_frame())? {
            self.publish(frame)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_rejection_is_not_treated_as_a_bad_frame() {
        let device = anyhow::anyhow!(pixelforge::PixelForgeError::NoSuitableDevice(
            "needs coincident DPB".into()
        ));
        assert!(VulkanDecoder::is_unsuitable_device(&device));

        let frame = anyhow::anyhow!(pixelforge::PixelForgeError::InvalidInput("bad".into()));
        assert!(!VulkanDecoder::is_unsuitable_device(&frame));
    }
}
