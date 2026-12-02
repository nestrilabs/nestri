#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;

use anyhow::Result;
use tokio::sync::mpsc;

mod decoder_pyro;
pub use decoder_pyro::PyroPicture;
pub use nesmedia::pyro_unit::encode as encode_pyro_unit;
#[cfg(target_os = "linux")]
mod decoder_vaapi;
mod decoder_vulkan;
mod plane_views;

pub use nesmedia::VideoCodec;

/// Set once the renderer's device was created able to decode PyroWave.
static PYROWAVE_CAPABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Record whether the device the renderer created can decode PyroWave; see
/// [`decodes`].
pub(crate) fn set_pyrowave_capable(capable: bool) {
    PYROWAVE_CAPABLE.store(capable, std::sync::atomic::Ordering::Relaxed);
}

/// Codecs the renderer's device was probed for and can decode with Vulkan
/// Video, one bit per codec. A device that decodes H.264 does not necessarily
/// decode H.265 or AV1, so this is filled per codec rather than from one
/// device requirement query.
static VULKAN_DECODE_CODECS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

const VULKAN_H264: u8 = 1 << 0;
const VULKAN_H265: u8 = 1 << 1;
const VULKAN_AV1: u8 = 1 << 2;

fn vulkan_bit(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::H264 => VULKAN_H264,
        VideoCodec::H265 => VULKAN_H265,
        VideoCodec::AV1 => VULKAN_AV1,
        VideoCodec::PyroWave => 0,
    }
}

/// Record which codecs the renderer's Vulkan device can decode; see
/// [`decodes`].
pub(crate) fn set_vulkan_decode_capable(codecs: &[VideoCodec]) {
    let bits = codecs
        .iter()
        .fold(0, |bits, codec| bits | vulkan_bit(*codec));
    VULKAN_DECODE_CODECS.store(bits, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the renderer's device can decode `codec` at `depth` with Vulkan
/// Video. H.264 is eight-bit; H.265 and AV1 are eight- or ten-bit.
fn vulkan_decodes(codec: VideoCodec, depth: u8) -> bool {
    let bits = VULKAN_DECODE_CODECS.load(std::sync::atomic::Ordering::Relaxed);
    match codec {
        VideoCodec::H264 => depth <= 8 && bits & VULKAN_H264 != 0,
        VideoCodec::H265 => depth <= 10 && bits & VULKAN_H265 != 0,
        VideoCodec::AV1 => depth <= 10 && bits & VULKAN_AV1 != 0,
        VideoCodec::PyroWave => false,
    }
}

#[cfg(test)]
pub(crate) fn reset_vulkan_decode_capable() {
    VULKAN_DECODE_CODECS.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// Codecs a decoder could not be built for, one bit per codec.
///
/// The probes behind [`decodes`] ask whether a decoder should work, and
/// building one is the only real answer. When it fails, the codec stops
/// being claimed, so the next capabilities message steers the host away from
/// it. Without this, the client went on claiming a codec it had just failed to
/// build a decoder for, and the host had no reason to send anything else.
/// It never clears for the life of the process, since a decoder that cannot
/// be built for a codec on this machine will not start working later.
static REFUSED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

fn refused_bit(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::H264 => 1,
        VideoCodec::H265 => 2,
        VideoCodec::AV1 => 4,
        VideoCodec::PyroWave => 8,
    }
}

/// Stop claiming `codec`; see [`REFUSED`].
pub(crate) fn refuse(codec: VideoCodec) {
    REFUSED.fetch_or(refused_bit(codec), std::sync::atomic::Ordering::Relaxed);
}

/// Whether a decoder for `codec` has already failed to build.
pub(crate) fn refused(codec: VideoCodec) -> bool {
    REFUSED.load(std::sync::atomic::Ordering::Relaxed) & refused_bit(codec) != 0
}

/// The render node VA-API decodes on, if any does. See
/// [`decoder_vaapi::render_node`].
pub(crate) fn vaapi_render_node() -> Option<&'static std::path::Path> {
    #[cfg(target_os = "linux")]
    {
        decoder_vaapi::render_node()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

// Mapping a wire codec byte onto this enum is the host's job, not ours: 0039
// puts the transport outside this boundary, and a codec id is a transport
// detail. `nesvideo` does it against `nestri-protocol`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFormat {
    NV12,
    P010,
}
impl std::fmt::Display for VideoFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VideoFormat::NV12 => write!(f, "NV12"),
            VideoFormat::P010 => write!(f, "P010_10LE"),
        }
    }
}

/// Newest-wins single-frame hand-off from the decode thread to the render
/// thread. The sender overwrites any unconsumed frame (dropping it) rather than
/// blocking or dropping the newest, so the renderer always sees the freshest
/// decoded frame. Replaces a depth-1 mpsc, whose `try_send` dropped the *newest*
/// frame when full.
#[derive(Clone)]
pub struct FrameSink {
    slot: std::sync::Arc<std::sync::Mutex<Option<DecodedFrame>>>,
    counts: std::sync::Arc<FrameCounts>,
    /// Wait for the slot instead of overwriting it. See [`Delivery`].
    lossless: bool,
    waker: FrameWaker,
}

/// Told, once, whenever a frame is published.
///
/// This is what lets a renderer wait for work instead of asking for it. A loop
/// that redraws unconditionally runs as fast as the GPU allows -- measured at
/// over 400 frames a second against a sixty frame stream, which is five
/// sixths of the work thrown away before it ever reaches a display, on a
/// machine that is also decoding video.
///
/// Set once and never replaced: there is one renderer, and a second one
/// quietly taking over the wakeups would be a bug rather than a feature.
pub type FrameWaker = std::sync::Arc<std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>>;

/// What the hand-off should do when the renderer has not taken the last frame.
///
/// The default is right for a session and wrong for a measurement, and the two
/// cannot be reconciled: a live stream wants the freshest frame and should
/// discard a stale one, while a dump needs every frame or it cannot be compared
/// against anything.
///
/// The difference is not small. A decoder can publish several frames inside one
/// `decode` call — VA-API exports every ready picture in a burst — so lockstep
/// pacing between access units does not prevent it. On a 600-frame corpus
/// `Newest` lost 27 frames this way.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Delivery {
    /// Overwrite an unread frame. The freshest frame wins; drops are expected
    /// under load and are the right answer there.
    Newest,
    /// Wait for the renderer to take the unread frame first. Only safe where
    /// something is guaranteed to be consuming — the file source under
    /// `--file-fps 0` — and bounded even then, so a stalled renderer cannot
    /// wedge the decode thread.
    Lossless,
}

/// What the hand-off has done, for anything that needs to know whether the
/// pipeline is quiescent.
///
/// A newest-wins slot drops frames by design, and silently. That is right for a
/// live session — the freshest frame is the one worth showing — and wrong for a
/// measurement, where a dropped frame is a hole in the dump. Counting both
/// makes the difference observable instead of inferred.
#[derive(Default)]
pub struct FrameCounts {
    decoded: std::sync::atomic::AtomicU64,
    dropped: std::sync::atomic::AtomicU64,
    discarded: std::sync::atomic::AtomicU64,
    stranded: std::sync::atomic::AtomicU64,
}

impl FrameCounts {
    /// Frames the decoder has published, whether or not anything took them.
    pub fn decoded(&self) -> u64 {
        self.decoded.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Frames overwritten before the renderer took them.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Access units the decoder threw away — nothing decodable yet, or a
    /// decode error — which will therefore never become a frame.
    ///
    /// Counted because without it the hold depth cannot be computed. Units in
    /// minus frames out is the decoder's hold *plus* everything it discarded,
    /// and discards accumulate for the life of the session: a client that
    /// joined before a keyframe and threw away a hundred units read as holding
    /// a hundred frames, permanently, while actually holding five.
    pub fn discarded(&self) -> u64 {
        self.discarded.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Units a decoder was still holding when it was torn down.
    ///
    /// These counters outlive any one decoder — the remote side can switch
    /// codec mid-stream, and the hand-off they publish through is the same one
    /// either way. A decoder destroyed mid-stream takes its undrained pictures
    /// with it, and without this those units sit in `decoded - published`
    /// forever: after one AV1-to-H.264 switch the hold read a constant 28
    /// frames for the rest of the session while the new decoder was actually
    /// holding none.
    ///
    /// Separate from `discarded` rather than folded into it, because the two
    /// have different causes and only one of them is about the stream: a
    /// discard means this unit was undecodable, a strand means a decoder went
    /// away still owing frames.
    pub fn stranded(&self) -> u64 {
        self.stranded.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Receiving half of [`FrameSink`].
pub struct FrameSource {
    slot: std::sync::Arc<std::sync::Mutex<Option<DecodedFrame>>>,
    counts: std::sync::Arc<FrameCounts>,
    waker: FrameWaker,
}

/// Create a newest-wins frame hand-off.
pub fn frame_channel(delivery: Delivery) -> (FrameSink, FrameSource) {
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let counts = std::sync::Arc::new(FrameCounts::default());
    let waker: FrameWaker = std::sync::Arc::new(std::sync::OnceLock::new());
    (
        FrameSink {
            slot: slot.clone(),
            counts: counts.clone(),
            lossless: delivery == Delivery::Lossless,
            waker: waker.clone(),
        },
        FrameSource {
            slot,
            counts,
            waker,
        },
    )
}

impl FrameSink {
    /// Note an access unit the decoder discarded rather than decoded.
    pub fn note_discarded(&self) {
        self.counts
            .discarded
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Note units a decoder took with it when it was torn down. See
    /// [`FrameCounts::stranded`].
    pub fn note_stranded(&self, units: u64) {
        self.counts
            .stranded
            .fetch_add(units, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether a frame is sitting here unread.
    ///
    /// Only meaningful as a gate for the end-of-stream drain, where publishing
    /// into an occupied slot would destroy the frame already in it.
    pub fn is_pending(&self) -> bool {
        self.slot.lock().expect("frame slot poisoned").is_some()
    }

    /// How long `Delivery::Lossless` waits for the renderer before giving up
    /// and overwriting anyway.
    ///
    /// The bound exists so a renderer that has stopped — a closed window, a
    /// lost device — cannot wedge the decode thread and with it shutdown. It is
    /// generous because under lockstep it is never reached; reaching it means
    /// something is wrong, and the drop is counted so the run says so.
    const LOSSLESS_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

    /// Publish a frame.
    ///
    /// Under `Delivery::Newest` this replaces (and drops) any not-yet-taken
    /// frame. Under `Delivery::Lossless` it waits for the slot first.
    pub fn send(&self, frame: DecodedFrame) {
        use std::sync::atomic::Ordering::Relaxed;

        if self.lossless {
            let deadline = std::time::Instant::now() + Self::LOSSLESS_WAIT;
            while self.is_pending() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
        }

        let previous = self
            .slot
            .lock()
            .expect("frame slot poisoned")
            .replace(frame);
        self.counts.decoded.fetch_add(1, Relaxed);
        if previous.is_some() {
            self.counts.dropped.fetch_add(1, Relaxed);
        }
        // After the slot is filled, so a renderer woken by this finds the frame
        // rather than racing the write that produced it.
        if let Some(wake) = self.waker.get() {
            wake();
        }
    }
}

impl FrameSource {
    /// Take the latest frame, if one has arrived since the last take.
    pub fn take(&self) -> Option<DecodedFrame> {
        self.slot.lock().expect("frame slot poisoned").take()
    }

    /// What the hand-off has published and dropped.
    pub fn counts(&self) -> std::sync::Arc<FrameCounts> {
        self.counts.clone()
    }

    /// Where to register what should happen when a frame lands here.
    pub fn waker(&self) -> FrameWaker {
        self.waker.clone()
    }
}

/// Handles for a Vulkan device the video decoder can share with the renderer.
///
/// All fields are cheap to clone (ash handles are `Arc`-like; the physical
/// device is `Copy`). The decoder adopts this device via pixelforge so decoded
/// images live on the renderer's device — no cross-device copy, no DMA-BUF.
///
/// The device must outlive the decoder; the renderer owns it and destroys it.
#[derive(Clone)]
pub struct SharedVulkanDevice {
    pub entry: ash::Entry,
    pub instance: ash::Instance,
    pub physical_device: ash::vk::PhysicalDevice,
    pub device: ash::Device,
    /// The family the renderer samples decoded pictures on.
    ///
    /// A decoded picture is a decoder-owned image, and images are shared between
    /// queue families explicitly. The decoder shares its pictures with its own
    /// decode and transfer families; the renderer's graphics family is a third
    /// one, and reading an image from a family it was not shared with is
    /// undefined. Naming it here is what puts it in the sharing set.
    pub graphics_family: u32,
    /// Whether the device was created with `VK_KHR_unified_image_layouts` and
    /// both of its feature bits. Passed on to pixelforge, which cannot ask the
    /// device itself; with it, decoded pictures are the decoder's own images in
    /// `GENERAL` rather than private copies.
    pub unified_image_layouts: bool,
    /// The queue PyroWave decodes on, when the device was created for it.
    pub pyro_queue: Option<(u32, u32)>,
    /// The lock the renderer holds around its own submissions, which nespyro
    /// takes too when it shares the render queue.
    pub queue_lock: nespyro::QueueLock,
    /// Whether the device was created for Vulkan Video decode. A device shared
    /// for PyroWave alone has none of pixelforge's additions.
    pub video_decode: bool,
}

/// A decoded picture the renderer samples in place, with no copy anywhere.
///
/// The luma and chroma planes of one multi-planar NV12 image, viewed as if they
/// were two ordinary single-component images — which is exactly the shape the
/// renderer's convert pass already wants. Legal because pixelforge creates its
/// pictures with `MUTABLE_FORMAT`; [`pixelforge::decoder::DecodedFrame`] reports
/// that as `plane_views`.
pub struct VulkanPicture {
    /// The decoder's own picture. Holding it keeps the DPB slot it occupies
    /// reserved, so the renderer drops it as soon as the GPU has finished
    /// sampling it — not before, and not much later either: once the decoder's
    /// spare slots are all pinned it falls back to copying pictures out.
    pub frame: pixelforge::decoder::DecodedFrame,
    /// `PLANE_0` viewed as `R8_UNORM`: full-resolution luma.
    ///
    /// Owned by the decoder's view cache, not by this picture — the decoder
    /// rotates through a handful of images, so views are made once per image and
    /// outlive any one frame.
    pub y_view: ash::vk::ImageView,
    /// `PLANE_1` viewed as `R8G8_UNORM`: half-resolution interleaved chroma.
    pub uv_view: ash::vk::ImageView,
}

/// A decoded video frame ready for the renderer to consume.
pub enum DecodedFrame {
    /// Zero-copy Vulkan frame: the hardware decoder's own picture on the
    /// renderer's device, sampled through per-plane views. Valid until the
    /// picture is dropped, which is the renderer's job.
    Vulkan(VulkanPicture),
    /// A PyroWave frame: three planes on the renderer's device, valid once
    /// their timeline point is reached. The renderer waits on it.
    PyroWave(PyroPicture),
    /// Zero-copy DMA-BUF frame from non-Vulkan hardware decoder.
    #[cfg(target_os = "linux")]
    DmaBuf {
        fd: OwnedFd,
        format: VideoFormat,
        width: u32,
        height: u32,
        offsets: [u32; 3],
        strides: [u32; 3],
        /// The DRM format modifier the decoder wrote this surface in.
        ///
        /// Not decoration: it *is* the memory layout. An importer that does
        /// not declare it gets whatever layout its own driver would have
        /// picked, which is only right by coincidence.
        ///
        /// `DRM_FORMAT_MOD_INVALID` when the driver did not say, which is not
        /// the same as linear and has to be handled as "unknown".
        modifier: u64,
    },
}

trait VideoDecoderImpl {
    fn decode(&mut self, data: &[u8], idr_tx: &mpsc::Sender<()>) -> Result<()>;

    fn flush(&mut self) -> Result<()>;

    /// Publish at most **one** picture the decoder is still holding, having
    /// ended the stream on the first call. `Ok(false)` once nothing is left.
    ///
    /// This exists because `flush` is unusable at end of stream: it emits every
    /// held picture at once, and the hand-off holds one, so all but the last
    /// are overwritten before the renderer can take them. On a 600-frame corpus
    /// that lost the final 31 frames and made the dump uncomparable.
    ///
    /// One at a time, gated on the hand-off being empty, is what lets the tail
    /// out without a queue and without pinning a DPB slot per held picture.
    fn drain_one(&mut self) -> Result<bool>;
}

pub enum VideoDecoder {
    Vulkan(decoder_vulkan::VulkanDecoder),
    PyroWave(decoder_pyro::PyroDecoder),
    #[cfg(target_os = "linux")]
    Vaapi(decoder_vaapi::VaapiDecoder),
}
/// Whether this client can decode `codec` at `depth` bits, on the decoder it
/// would actually end up using.
///
/// The answer has to account for the path, not just the hardware: the Vulkan
/// decoder here handles eight-bit H.264 only, so a device whose driver decodes
/// ten-bit HEVC still cannot if the session is pinned to it.
/// `NESTRI_VIDEO_DECODER` is honoured for the same reason it is honoured when
/// choosing one.
///
/// The Vulkan path counts once the renderer's device exists. Before that, a
/// client with no VA-API (every Windows client) has nothing to offer, so the
/// capabilities have to be said again once the device is up.
///
/// Used to decide what to ask the host for, so a wrong `true` here is a black
/// screen. Everything it cannot establish reads as `false`, and a codec whose
/// decoder has already failed to build reads as `false` too.
pub fn decodes(codec: VideoCodec, depth: u8) -> bool {
    if refused(codec) {
        return false;
    }
    // Whatever the depth asked for: the planes are sixteen-bit regardless.
    if codec == VideoCodec::PyroWave {
        return PYROWAVE_CAPABLE.load(std::sync::atomic::Ordering::Relaxed);
    }
    let forced = std::env::var("NESTRI_VIDEO_DECODER")
        .unwrap_or_default()
        .to_lowercase();

    // Being pinned to it is a decision the session has already made, so answer
    // from the same per-codec probe the unpinned path uses.
    if forced == "vulkan" {
        return vulkan_decodes(codec, depth);
    }

    // Tried first when nothing is forced, so what it decodes counts whatever
    // VA-API says.
    if forced.is_empty() && vulkan_decodes(codec, depth) {
        return true;
    }

    #[cfg(target_os = "linux")]
    {
        decoder_vaapi::vaapi_decodes(codec, depth)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

impl VideoDecoder {
    pub fn new(
        frame_tx: FrameSink,
        codec: VideoCodec,
        shared_device: Option<SharedVulkanDevice>,
    ) -> Result<Self> {
        // PyroWave has one decoder, nespyro, on the renderer's own device.
        // None of the others can read it, so there is nothing to fall back to.
        if codec == VideoCodec::PyroWave {
            let shared = shared_device
                .ok_or_else(|| anyhow::anyhow!("PyroWave needs the renderer's device"))?;
            return Ok(VideoDecoder::PyroWave(decoder_pyro::PyroDecoder::new(
                frame_tx, shared,
            )?));
        }

        let forced_decoder = std::env::var("NESTRI_VIDEO_DECODER")
            .unwrap_or_default()
            .to_lowercase();

        // The Vulkan decoder is only usable when it can share the renderer's
        // device — otherwise its images would live on a device the renderer
        // cannot sample. Skip it (fall back) when no shared device is available.
        let wants_vulkan = forced_decoder.is_empty() || forced_decoder == "vulkan";
        let shared_device = shared_device.filter(|s| s.video_decode);
        if wants_vulkan && shared_device.is_some() {
            let shared = shared_device.clone().expect("checked above");
            match decoder_vulkan::VulkanDecoder::new(frame_tx.clone(), codec, shared) {
                Ok(vulkan_dec) => return Ok(VideoDecoder::Vulkan(vulkan_dec)),
                Err(e) => tracing::error!("failed to create Vulkan decoder: {}", e),
            }
        } else if wants_vulkan {
            // Said out loud, because the fallback is silent otherwise and it is
            // not cheap. Measured on one machine at 1080p60: Vulkan Video holds
            // one picture before emitting it, VA-API holds five — four frames,
            // about 67 ms, paid by every session that lands here without
            // anything in the log to say why.
            //
            // `shared_device` is `None` when the physical device did not
            // advertise video decode to pixelforge. On Intel that is the usual
            // cause and it is a switch rather than a limitation: ANV keeps
            // Vulkan Video behind `ANV_DEBUG=video-decode,video-encode`.
            tracing::info!(
                "no Vulkan Video decode on this device, falling back — the decoder \
                 will hold more frames than the Vulkan path would, which is latency \
                 the session cannot get back. On Intel, try \
                 ANV_DEBUG=video-decode,video-encode"
            );
        }
        #[cfg(target_os = "linux")]
        if forced_decoder.is_empty() || forced_decoder == "vaapi" {
            match decoder_vaapi::VaapiDecoder::new(frame_tx.clone(), codec) {
                Ok(vaapi_dec) => return Ok(VideoDecoder::Vaapi(vaapi_dec)),
                Err(e) => tracing::error!("failed to create VA-API decoder: {}", e),
            }
        }
        Err(anyhow::anyhow!(
            "could not create video decoder for {codec:?}"
        ))
    }

    pub fn decode(&mut self, data: &[u8], idr_tx: &mpsc::Sender<()>) -> Result<()> {
        if let VideoDecoder::Vulkan(d) = self {
            match d.decode(data, idr_tx) {
                Ok(()) => return Ok(()),
                Err(e) if decoder_vulkan::VulkanDecoder::is_unsuitable_device(&e) => {
                    // The probe said the device supports this codec, but the
                    // stream's parameters need a capability it does not have.
                    // AV1 on RADV is the case here: no coincident DPB. Stop
                    // claiming the codec and use VA-API for the session.
                    let codec = d.codec();
                    let frame_tx = d.frame_tx();
                    refuse(codec);
                    tracing::warn!(
                        "Vulkan decoder cannot run {codec:?} on this device ({e}); \
                         falling back to VA-API and no longer claiming it"
                    );
                    #[cfg(target_os = "linux")]
                    {
                        *self =
                            VideoDecoder::Vaapi(decoder_vaapi::VaapiDecoder::new(frame_tx, codec)?);
                        return self.decode(data, idr_tx);
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = frame_tx;
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        match self {
            VideoDecoder::Vulkan(_) => unreachable!("handled above"),
            VideoDecoder::PyroWave(d) => d.decode(data, idr_tx),
            #[cfg(target_os = "linux")]
            VideoDecoder::Vaapi(d) => d.decode(data, idr_tx),
        }
    }

    /// See [`VideoDecoderImpl::drain_one`].
    pub fn drain_one(&mut self) -> Result<bool> {
        match self {
            VideoDecoder::Vulkan(d) => d.drain_one(),
            VideoDecoder::PyroWave(d) => d.drain_one(),
            #[cfg(target_os = "linux")]
            VideoDecoder::Vaapi(d) => d.drain_one(),
        }
    }

    pub fn flush(&mut self) -> Result<()> {
        match self {
            VideoDecoder::Vulkan(d) => d.flush(),
            VideoDecoder::PyroWave(d) => d.flush(),
            #[cfg(target_os = "linux")]
            VideoDecoder::Vaapi(d) => d.flush(),
        }
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    /// The capability bitmap is process-wide; tests that write it must not
    /// interleave.
    static CAPABILITY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A codec whose decoder failed to build stops being claimed, whatever the
    /// probes say, and only that codec does.
    #[test]
    fn a_refused_codec_is_no_longer_claimed() {
        let _guard = CAPABILITY_LOCK.lock().unwrap();
        refuse(VideoCodec::AV1);
        assert!(!decodes(VideoCodec::AV1, 8));
        assert!(!decodes(VideoCodec::AV1, 10));
        for other in [VideoCodec::H264, VideoCodec::H265, VideoCodec::PyroWave] {
            assert!(!refused(other), "refusing AV1 refused {other:?}");
        }
    }

    /// One device requirement query is not evidence for the other codecs: the
    /// probe answers per codec, and only the codecs it passed are claimed.
    #[test]
    fn a_vulkan_decode_device_claims_each_codec_it_probed() {
        if std::env::var_os("NESTRI_VIDEO_DECODER").is_some() {
            return;
        }
        let _guard = CAPABILITY_LOCK.lock().unwrap();
        reset_vulkan_decode_capable();
        set_vulkan_decode_capable(&[VideoCodec::H265, VideoCodec::AV1]);

        assert!(vulkan_decodes(VideoCodec::H265, 8));
        assert!(vulkan_decodes(VideoCodec::H265, 10));
        assert!(vulkan_decodes(VideoCodec::AV1, 8));
        assert!(vulkan_decodes(VideoCodec::AV1, 10));
        assert!(
            !vulkan_decodes(VideoCodec::H264, 8),
            "H.264 was not probed and must not be claimed"
        );
        assert!(
            !vulkan_decodes(VideoCodec::H265, 12),
            "H.265 above ten bits is not supported"
        );

        reset_vulkan_decode_capable();
    }

    /// Without VA-API, which is every Windows client, the renderer's Vulkan
    /// Video decoder is the only thing that decodes, and it has to be claimed
    /// or the client offers the host nothing.
    #[test]
    fn a_vulkan_decode_device_claims_eight_bit_h264() {
        if std::env::var_os("NESTRI_VIDEO_DECODER").is_some() {
            return;
        }
        let _guard = CAPABILITY_LOCK.lock().unwrap();
        reset_vulkan_decode_capable();
        set_vulkan_decode_capable(&[VideoCodec::H264]);
        assert!(decodes(VideoCodec::H264, 8));
        assert!(
            !vulkan_decodes(VideoCodec::H265, 8),
            "H.265 was not probed and must not be claimed"
        );
        reset_vulkan_decode_capable();
    }
}
