use std::cell::RefCell;
use std::rc::Rc;

use anyhow::{Result, anyhow};
use tokio::sync::mpsc;

use super::{DecodedFrame, FrameSink, VideoCodec, VideoDecoderImpl, VideoFormat};

use cros_codecs::backend::vaapi::decoder::{VaapiBackend, VaapiDecodedHandle};
use cros_codecs::bitstream_utils::NalIterator;
use cros_codecs::codec::h264::parser::Nalu as H264Nalu;
use cros_codecs::codec::h265::parser::Nalu as H265Nalu;
use cros_codecs::decoder::stateless::av1::Av1;
use cros_codecs::decoder::stateless::h264::H264;
use cros_codecs::decoder::stateless::h265::H265;
use cros_codecs::decoder::stateless::{DecodeError, StatelessDecoder, StatelessVideoDecoder};
use cros_codecs::decoder::{BlockingMode, DecodedHandle, DecoderEvent};
use cros_codecs::video_frame::{ReadMapping, VideoFrame, WriteMapping};
use cros_codecs::{DecodedFormat, Fourcc, Resolution};

use cros_codecs::libva::{Display, Surface, UsageHint};

// ── VaFrame: minimal VideoFrame for cros-codecs ────────────────────────────

struct VaFrame {
    fourcc: Fourcc,
    resolution: Resolution,
    plane_pitch: Vec<usize>,
    plane_size: Vec<usize>,
}
/// The two 4:2:0 semi-planar layouts this decoder allocates, as
/// `(fourcc, bytes per sample, the format the renderer will read)`.
///
/// Listed rather than derived, because deriving it means
/// `DecodedFormat::from(Fourcc)`, and that is a `todo!()` for everything but
/// I420, NV12 and MM21 - a panic, not an error, on the first ten-bit picture.
const LAYOUTS: [(&[u8; 4], usize, VideoFormat); 2] = [
    (b"NV12", 1, VideoFormat::NV12),
    (b"P010", 2, VideoFormat::P010),
];

/// What to allocate for a stream the backend decodes as `format`.
///
/// Ten-bit 4:2:0 comes back as `I010` because that is what the VA-API backend
/// names the `YUV420_10` row of its format table; the surface it wants is
/// P010, which is the semi-planar member of that pair.
fn layout_for(format: DecodedFormat) -> Option<(Fourcc, usize, VideoFormat)> {
    let want: &[u8; 4] = match format {
        DecodedFormat::NV12 | DecodedFormat::I420 => b"NV12",
        DecodedFormat::I010 => b"P010",
        _ => return None,
    };
    LAYOUTS
        .iter()
        .find(|(fourcc, _, _)| *fourcc == want)
        .map(|(fourcc, bpp, video)| (Fourcc::from(*fourcc), *bpp, *video))
}

impl VaFrame {
    fn new(fourcc: Fourcc, resolution: Resolution) -> Self {
        let bytes_per_sample = LAYOUTS
            .iter()
            .find(|(candidate, _, _)| Fourcc::from(*candidate) == fourcc)
            .map(|(_, bpp, _)| *bpp)
            .unwrap_or(1);
        // Both layouts are 4:2:0 semi-planar: a full-resolution luma plane and
        // one interleaved chroma plane at half height and the same pitch.
        let pitch = resolution.width as usize * bytes_per_sample;
        let luma = pitch * resolution.height as usize;
        Self {
            fourcc,
            resolution,
            plane_pitch: vec![pitch, pitch],
            plane_size: vec![luma, luma / 2],
        }
    }
}
impl std::fmt::Debug for VaFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaFrame")
            .field("fourcc", &self.fourcc)
            .field("resolution", &self.resolution)
            .finish()
    }
}

struct VaMapping;
impl<'a> ReadMapping<'a> for VaMapping {
    fn get(&self) -> Vec<&[u8]> {
        vec![]
    }
}
impl<'a> WriteMapping<'a> for VaMapping {
    fn get(&self) -> Vec<RefCell<&'a mut [u8]>> {
        vec![]
    }
}
impl VideoFrame for VaFrame {
    type MemDescriptor = ();
    type NativeHandle = Surface<()>;
    fn fourcc(&self) -> Fourcc {
        self.fourcc
    }
    /// Overridden because the default is `DecodedFormat::from(self.fourcc())`,
    /// whose fallback arm is a `todo!()`. Every plane helper on this trait
    /// calls it, so a P010 frame would panic on construction rather than
    /// report anything.
    fn decoded_format(&self) -> std::result::Result<DecodedFormat, String> {
        match self.fourcc.to_string().as_str() {
            "NV12" => Ok(DecodedFormat::NV12),
            "P010" => Ok(DecodedFormat::I010),
            other => Err(format!("no decoded format for {other}")),
        }
    }
    fn resolution(&self) -> Resolution {
        self.resolution
    }
    fn get_plane_size(&self) -> Vec<usize> {
        self.plane_size.clone()
    }
    fn get_plane_pitch(&self) -> Vec<usize> {
        self.plane_pitch.clone()
    }
    fn map<'a>(&'a self) -> Result<Box<dyn ReadMapping<'a> + 'a>, String> {
        Ok(Box::new(VaMapping))
    }
    fn map_mut<'a>(&'a mut self) -> Result<Box<dyn WriteMapping<'a> + 'a>, String> {
        Ok(Box::new(VaMapping))
    }
    fn to_native_handle(&self, display: &Rc<Display>) -> Result<Self::NativeHandle, String> {
        let rt = match self.fourcc.to_string().as_str() {
            "NV12" => cros_codecs::libva::VA_RT_FORMAT_YUV420,
            "P010" => cros_codecs::libva::VA_RT_FORMAT_YUV420_10,
            other => return Err(format!("no RT format for {other}")),
        };
        let mut s = display
            .create_surfaces(
                rt,
                Some(u32::from(self.fourcc)),
                self.resolution.width,
                self.resolution.height,
                Some(UsageHint::USAGE_HINT_DECODER),
                vec![()],
            )
            .map_err(|e| format!("vaCreateSurfaces: {e}"))?;
        Ok(s.pop().unwrap())
    }
}

// ── Inner decoder enum ────────────────────────────────────────────────────
//
// All three codecs share the same VAAPI handle type:
//   Rc<RefCell<VaapiDecodedHandle<VaFrame>>>
// so the dispatch macros produce uniform types across variants.

macro_rules! vaapi_dispatch {
    ($self:expr, $method:ident $(, $arg:expr)*) => {
        match &mut $self.decoder {
            VaapiDecoderInner::H264(d) => d.$method($($arg),*),
            VaapiDecoderInner::H265(d) => d.$method($($arg),*),
            VaapiDecoderInner::AV1(d) => d.$method($($arg),*),
        }
    };
}

macro_rules! vaapi_dispatch_ref {
    ($self:expr, $method:ident $(, $arg:expr)*) => {
        match &$self.decoder {
            VaapiDecoderInner::H264(d) => d.$method($($arg),*),
            VaapiDecoderInner::H265(d) => d.$method($($arg),*),
            VaapiDecoderInner::AV1(d) => d.$method($($arg),*),
        }
    };
}

enum VaapiDecoderInner {
    H264(StatelessDecoder<H264, VaapiBackend<VaFrame>>),
    H265(StatelessDecoder<H265, VaapiBackend<VaFrame>>),
    AV1(StatelessDecoder<Av1, VaapiBackend<VaFrame>>),
}

// ── VaapiDecoder ───────────────────────────────────────────────────────────

/// How far one call into the decoder got.
enum Step {
    Done,
    Failed,
    /// The stream changed size, and the decoder is to be replaced.
    Resized,
}

pub(crate) struct VaapiDecoder {
    frame_tx: FrameSink,
    codec: VideoCodec,
    decoder: VaapiDecoderInner,
    display: Rc<Display>,

    visible_width: u32,
    visible_height: u32,
    coded_width: u32,
    coded_height: u32,

    /// The surface format the stream needs, from the last format change.
    /// Starts at eight-bit NV12 because that is what a stream is until it says
    /// otherwise, and every stream says so before its first picture.
    fourcc: Fourcc,
    video_format: VideoFormat,

    frame_count: u64,
    awaiting_idr: bool,
    /// Whether the end-of-stream flush has been issued.
    flushed: bool,
}

/// Whether this device can decode 4:2:0 `codec` at `depth` bits.
///
/// Asked of the driver rather than assumed, by creating the config such a
/// stream would need and seeing whether it is refused. Nothing else is a real
/// answer: support varies by codec and by depth on the same device - Intel
/// decodes ten-bit HEVC on hardware that will not touch ten-bit AV1 - and a
/// table of what each generation does would be wrong the week it was written.
///
/// The config is thrown away immediately; this only runs at startup.
pub(crate) fn vaapi_decodes(codec: VideoCodec, depth: u8) -> bool {
    open_display().is_ok_and(|display| display_decodes(&display, codec, depth))
}

/// Whether `display` decodes `codec` at `depth` bits. See [`vaapi_decodes`].
fn display_decodes(display: &Rc<Display>, codec: VideoCodec, depth: u8) -> bool {
    use cros_codecs::libva::{VAConfigAttrib, VAConfigAttribType, VAEntrypoint, VAProfile};

    // Ten-bit H.264 is High 10, which the sender refuses to encode, so
    // claiming it would ask for something that cannot arrive.
    let profile = match (codec, depth) {
        (VideoCodec::H264, 8) => VAProfile::VAProfileH264High,
        (VideoCodec::H264, _) => return false,
        (VideoCodec::H265, 8) => VAProfile::VAProfileHEVCMain,
        (VideoCodec::H265, _) => VAProfile::VAProfileHEVCMain10,
        // One AV1 profile covers both depths; the RT format is what separates
        // them, which is exactly what this asks about.
        (VideoCodec::AV1, _) => VAProfile::VAProfileAV1Profile0,
        // Not a VA-API codec; nespyro decodes it.
        (VideoCodec::PyroWave, _) => return false,
    };
    let rt_format = if depth >= 10 {
        cros_codecs::libva::VA_RT_FORMAT_YUV420_10
    } else {
        cros_codecs::libva::VA_RT_FORMAT_YUV420
    };
    display
        .create_config(
            vec![VAConfigAttrib {
                type_: VAConfigAttribType::VAConfigAttribRTFormat,
                value: rt_format,
            }],
            profile,
            VAEntrypoint::VAEntrypointVLD,
        )
        .is_ok()
}

/// The render node VA-API decodes on, chosen once for the whole process.
///
/// Once, because three things have to agree on it: the capabilities sent to
/// the host, the decoder, and the renderer's choice of GPU, which prefers the
/// one behind this node so decoded pictures never cross between GPUs.
///
/// `NESTRI_VAAPI_DEVICE` names a node outright. Otherwise each node is tried,
/// the display GPU first, and the first whose driver initialises and decodes
/// something wins. It used to be whichever node `/dev/dri` listed first, which
/// on a laptop pairing an APU with a dGPU that has no video engine meant a
/// coin toss between working and a driver that will not initialise.
pub(crate) fn render_node() -> Option<&'static std::path::Path> {
    static NODE: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    NODE.get_or_init(choose_render_node).as_deref()
}

fn choose_render_node() -> Option<std::path::PathBuf> {
    if let Ok(path) = std::env::var("NESTRI_VAAPI_DEVICE") {
        tracing::info!("VA-API decodes on {path}, as NESTRI_VAAPI_DEVICE says");
        return Some(path.into());
    }

    let mut nodes: Vec<std::path::PathBuf> = std::fs::read_dir("/dev/dri")
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("renderD"))
        .map(|e| e.path())
        .collect();
    nodes.sort();
    // Stable, so nodes keep their numeric order within each group.
    nodes.sort_by_key(|node| !is_boot_vga(node));

    for node in nodes {
        let shown = node.display();
        match Display::open_drm_display(&node) {
            Ok(display) => {
                let decodes = [VideoCodec::H264, VideoCodec::H265, VideoCodec::AV1]
                    .into_iter()
                    .any(|codec| display_decodes(&display, codec, 8));
                if decodes {
                    tracing::info!("VA-API decodes on {shown}");
                    return Some(node);
                }
                tracing::info!("{shown}: VA-API decodes none of H.264, H.265 or AV1; skipping");
            }
            Err(e) => tracing::info!("{shown}: VA-API will not initialise ({e:?}); skipping"),
        }
    }
    tracing::warn!("no render node decodes video through VA-API");
    None
}

/// Whether the GPU behind `node` is the one the firmware brought up the
/// display on -- the GPU the desktop is most likely drawn by.
fn is_boot_vga(node: &std::path::Path) -> bool {
    let Some(name) = node.file_name() else {
        return false;
    };
    std::fs::read_to_string(
        std::path::Path::new("/sys/class/drm")
            .join(name)
            .join("device/boot_vga"),
    )
    .is_ok_and(|s| s.trim() == "1")
}

/// The chosen render node, opened as a VA-API display.
fn open_display() -> Result<Rc<Display>> {
    let node = render_node().ok_or_else(|| anyhow!("no render node decodes through VA-API"))?;
    Display::open_drm_display(node)
        .map_err(|e| anyhow!("Failed to open renderD device {}: {e:?}", node.display()))
}

impl VaapiDecoder {
    fn create_decoder(display: &Rc<Display>, codec: VideoCodec) -> Result<VaapiDecoderInner> {
        let blocking = BlockingMode::NonBlocking;
        match codec {
            VideoCodec::PyroWave => Err(anyhow!("PyroWave is not a VA-API codec")),
            VideoCodec::H264 => Ok(VaapiDecoderInner::H264(
                StatelessDecoder::<H264, VaapiBackend<VaFrame>>::new_vaapi(
                    Rc::clone(display),
                    blocking,
                )
                .map_err(|e| anyhow!("new_vaapi h264: {e:?}"))?,
            )),
            VideoCodec::H265 => Ok(VaapiDecoderInner::H265(
                StatelessDecoder::<H265, VaapiBackend<VaFrame>>::new_vaapi(
                    Rc::clone(display),
                    blocking,
                )
                .map_err(|e| anyhow!("new_vaapi h265: {e:?}"))?,
            )),
            VideoCodec::AV1 => Ok(VaapiDecoderInner::AV1(
                StatelessDecoder::<Av1, VaapiBackend<VaFrame>>::new_vaapi(
                    Rc::clone(display),
                    blocking,
                )
                .map_err(|e| anyhow!("new_vaapi av1: {e:?}"))?,
            )),
        }
    }

    /// Export a decoded frame as DRM PRIME fd.
    /// The handle type is Rc<RefCell<VaapiDecodedHandle<VaFrame>>> for all codecs.
    fn export_frame(&mut self, handle: Rc<RefCell<VaapiDecodedHandle<VaFrame>>>) -> Result<()> {
        handle.sync().map_err(|e| anyhow!("sync: {e}"))?;
        let handle_ref = handle.borrow();
        let surface = handle_ref.surface();

        let prime = surface
            .export_prime()
            .map_err(|e| anyhow!("vaExportSurfaceHandle: {e}"))?;

        if prime.objects.is_empty() || prime.layers.is_empty() {
            return Err(anyhow!("empty DRM PRIME descriptor"));
        }

        let vis_w = self.visible_width;
        let vis_h = self.visible_height;

        let layers = prime.layers;
        let mut objects = prime.objects;

        // Handle two possible DRM PRIME layouts. The export asks for composed
        // layers, so the first is what drivers give; the second is kept for
        // one that ignores the flag.
        // 1. Single layer with 2 planes: layer[0].offset[0]=Y, layer[0].offset[1]=UV
        // 2. Two layers with 1 plane each: layer[0]=Y, layer[1]=UV
        let (y_offset, y_stride, y_object, uv_offset, uv_stride, uv_object) =
            if layers.len() == 1 && layers[0].num_planes >= 2 {
                let layer = &layers[0];
                // UV pitch should match Y pitch for NV12; if it's 0, use Y pitch
                let uv_pitch = if layer.pitch[1] > 0 {
                    layer.pitch[1]
                } else {
                    layer.pitch[0]
                };
                (
                    layer.offset[0],
                    layer.pitch[0],
                    layer.object_index[0],
                    layer.offset[1],
                    uv_pitch,
                    layer.object_index[1],
                )
            } else if layers.len() >= 2 {
                let (y_layer, uv_layer) = (&layers[0], &layers[1]);
                (
                    y_layer.offset[0],
                    y_layer.pitch[0],
                    y_layer.object_index[0],
                    uv_layer.offset[0],
                    uv_layer.pitch[0],
                    uv_layer.object_index[0],
                )
            } else {
                return Err(anyhow!(
                    "DRM PRIME descriptor has one single-plane layer; a 4:2:0 picture needs two"
                ));
            };

        // The importer binds both planes to one allocation, so both have to
        // live in the same object. It took the *last* object regardless, which
        // on a driver exporting one object per plane read the luma from the
        // chroma buffer.
        if y_object != uv_object {
            return Err(anyhow!(
                "decoded picture's planes are in separate dma-bufs ({y_object} and {uv_object}); \
                 importing that is not supported"
            ));
        }
        let index = y_object as usize;
        if index >= objects.len() {
            return Err(anyhow!(
                "DRM PRIME plane names object {index} of {}",
                objects.len()
            ));
        }
        let obj = objects.swap_remove(index);

        let offsets = [y_offset as u32, uv_offset as u32, 0u32];
        let strides = [y_stride as u32, uv_stride as u32, 0u32];

        let format = self.video_format;

        drop(handle_ref);

        let fd = obj.fd;
        // The layout the driver actually wrote, which the importer needs in
        // order to read it back the same way.
        let modifier = obj.drm_format_modifier;

        self.frame_tx.send(DecodedFrame::DmaBuf {
            modifier,
            fd,
            format,
            width: vis_w,
            height: vis_h,
            offsets,
            strides,
        });

        Ok(())
    }

    /// Whether the stream changed size. Nothing more is read from this decoder
    /// once it has: see [`Self::rebuild`].
    fn process_events(&mut self) -> Result<bool> {
        loop {
            let event = vaapi_dispatch!(self, next_event);
            match event {
                Some(DecoderEvent::FrameReady(handle)) => {
                    self.export_frame(handle)?;
                }
                Some(DecoderEvent::FormatChanged) => {
                    let info = vaapi_dispatch_ref!(self, stream_info);
                    if let Some(info) = info {
                        let coded = info.coded_resolution;
                        let resized = self.coded_width != 0
                            && (coded.width, coded.height) != (self.coded_width, self.coded_height);
                        self.coded_width = coded.width;
                        self.coded_height = coded.height;
                        self.visible_width = info.display_resolution.width;
                        self.visible_height = info.display_resolution.height;
                        // What the backend says it will decode into. Read here
                        // rather than assumed, because a ten-bit stream needs a
                        // ten-bit surface and asking for an eight-bit one fails
                        // at the first picture with `invalid parameter`.
                        match layout_for(info.format) {
                            Some((fourcc, _, video_format)) => {
                                if self.video_format != video_format {
                                    tracing::info!(
                                        "VA-API surface format: {video_format} ({:?})",
                                        info.format
                                    );
                                }
                                self.fourcc = fourcc;
                                self.video_format = video_format;
                            }
                            None => {
                                tracing::warn!(
                                    "VA-API decodes this stream as {:?}, which this renderer \
                                     cannot read; leaving surfaces at {}",
                                    info.format,
                                    self.video_format
                                );
                            }
                        }
                        tracing::info!(
                            "VA-API fmt: coded={}x{} vis={}x{}",
                            self.coded_width,
                            self.coded_height,
                            self.visible_width,
                            self.visible_height,
                        );
                        if resized {
                            return Ok(true);
                        }
                    }
                }
                None => break,
            }
        }
        Ok(false)
    }

    /// Replace the decoder with a fresh one, for a stream that changed size.
    ///
    /// cros-codecs does not survive a size change in place. Its AV1 decoder
    /// carries the previous stream's picture size into the new sequence and
    /// keeps the previous stream's reference pictures, the next decode fails
    /// with an invalid parameter, and nothing decodes again until the decoder
    /// is replaced. A fresh decoder takes the same stream without complaint --
    /// switching codec, which makes one, was the only way out -- so one is made
    /// here, for every codec rather than only the one seen failing.
    fn rebuild(&mut self) -> Result<()> {
        tracing::info!(
            "stream resized to {}x{}, rebuilding the VA-API decoder",
            self.coded_width,
            self.coded_height,
        );
        self.decoder = Self::create_decoder(&self.display, self.codec)?;
        // Unknown again, so the fresh decoder's first format is not read as
        // another change.
        self.coded_width = 0;
        self.coded_height = 0;
        self.visible_width = 0;
        self.visible_height = 0;
        self.awaiting_idr = false;
        Ok(())
    }

    /// Feed one coded unit. `true` when it changed the stream's size, in which
    /// case the rest of it was not decoded.
    fn decode_unit(&mut self, data: &[u8], idr_tx: &mpsc::Sender<()>) -> Result<bool> {
        let resized = match self.codec {
            VideoCodec::H264 => {
                let mut iter = NalIterator::<H264Nalu>::new(data);
                self.decode_h26x(&mut iter, idr_tx)
            }
            VideoCodec::H265 => {
                let mut iter = NalIterator::<H265Nalu>::new(data);
                self.decode_h26x(&mut iter, idr_tx)
            }
            VideoCodec::AV1 => self.decode_av1(data, idr_tx)?,
            VideoCodec::PyroWave => unreachable!("a VA-API decoder is never built for PyroWave"),
        };
        if resized {
            return Ok(true);
        }
        self.process_events()
    }

    fn decode_one(&mut self, data: &[u8], idr_tx: &mpsc::Sender<()>, frameno: u64) -> Step {
        let coded = vaapi_dispatch_ref!(self, stream_info)
            .map(|i| i.coded_resolution)
            .unwrap_or(Resolution {
                width: self.coded_width.max(64),
                height: self.coded_height.max(64),
            });
        let coded = RefCell::new(coded);
        // Both of these are re-read after every event, because a sequence
        // change arrives as an event *inside* the loop below and changes them.
        // Holding the format by value here is what made a stream that switched
        // to ten bits mid-session allocate one last eight-bit surface against a
        // ten-bit context: `invalid parameter`, on every picture after the
        // first, until the client was restarted onto an already-ten-bit stream.
        let fourcc = RefCell::new(self.fourcc);
        let mut alloc_cb =
            || -> Option<VaFrame> { Some(VaFrame::new(*fourcc.borrow(), *coded.borrow())) };

        loop {
            match vaapi_dispatch!(self, decode, frameno, data, &mut alloc_cb) {
                Ok(_) => return Step::Done,
                Err(DecodeError::CheckEvents) | Err(DecodeError::NotEnoughOutputBuffers(_)) => {
                    match self.process_events() {
                        Ok(true) => return Step::Resized,
                        Ok(false) => {}
                        Err(e) => {
                            tracing::warn!("VAAPI event processing error: {e}");
                            return Step::Done;
                        }
                    }
                    let info = vaapi_dispatch_ref!(self, stream_info);
                    if let Some(info) = info {
                        *coded.borrow_mut() = info.coded_resolution;
                    }
                    *fourcc.borrow_mut() = self.fourcc;
                }
                Err(e) => {
                    // Discarded, not held: see `FrameCounts::discarded`.
                    self.frame_tx.note_discarded();
                    if !self.awaiting_idr {
                        tracing::warn!("VAAPI err: {e:?}");
                        let _ = idr_tx.blocking_send(());
                        self.awaiting_idr = true;
                    }
                    return Step::Failed;
                }
            }
        }
    }

    /// `true` when the stream changed size partway through.
    fn decode_h26x(
        &mut self,
        nal_iter: &mut dyn Iterator<Item = std::borrow::Cow<'_, [u8]>>,
        idr_tx: &mpsc::Sender<()>,
    ) -> bool {
        let fc = self.frame_count;
        for nalu in nal_iter {
            match self.decode_one(nalu.as_ref(), idr_tx, fc) {
                Step::Done => {}
                Step::Failed => break,
                Step::Resized => return true,
            }
        }
        false
    }

    /// `true` when the stream changed size partway through.
    fn decode_av1(&mut self, data: &[u8], idr_tx: &mpsc::Sender<()>) -> Result<bool> {
        let mut remaining = data;
        let mut errored = false;
        let fc = self.frame_count;
        let coded = Resolution {
            width: self.coded_width.max(64),
            height: self.coded_height.max(64),
        };
        let coded = RefCell::new(coded);
        // Both of these are re-read after every event, because a sequence
        // change arrives as an event *inside* the loop below and changes them.
        // Holding the format by value here is what made a stream that switched
        // to ten bits mid-session allocate one last eight-bit surface against a
        // ten-bit context: `invalid parameter`, on every picture after the
        // first, until the client was restarted onto an already-ten-bit stream.
        let fourcc = RefCell::new(self.fourcc);
        let mut alloc_cb =
            || -> Option<VaFrame> { Some(VaFrame::new(*fourcc.borrow(), *coded.borrow())) };

        while !remaining.is_empty() && !errored {
            match vaapi_dispatch!(self, decode, fc, remaining, &mut alloc_cb) {
                Ok(n) => remaining = &remaining[n..],
                Err(DecodeError::CheckEvents) | Err(DecodeError::NotEnoughOutputBuffers(_)) => {
                    match self.process_events() {
                        Ok(true) => return Ok(true),
                        Ok(false) => {}
                        Err(e) => {
                            tracing::warn!("VAAPI event processing error: {e}");
                            break;
                        }
                    }
                    let info = vaapi_dispatch_ref!(self, stream_info);
                    if let Some(info) = info {
                        *coded.borrow_mut() = info.coded_resolution;
                    }
                    *fourcc.borrow_mut() = self.fourcc;
                }
                Err(e) => {
                    self.frame_tx.note_discarded();
                    if !self.awaiting_idr {
                        tracing::warn!("VAAPI AV1 err: {e:?}");
                        let _ = idr_tx.blocking_send(());
                        self.awaiting_idr = true;
                    }
                    errored = true;
                }
            }
        }
        self.process_events()
    }
}
impl VaapiDecoder {
    pub(crate) fn new(frame_tx: FrameSink, codec: VideoCodec) -> Result<Self> {
        let display = open_display()?;

        let vendor = display
            .query_vendor_string()
            .unwrap_or_else(|_| "unknown".into());
        tracing::info!("VAAPI display: {vendor} codec={codec:?}");

        let decoder = Self::create_decoder(&display, codec)?;

        Ok(Self {
            fourcc: Fourcc::from(b"NV12"),
            video_format: VideoFormat::NV12,
            frame_tx,
            codec,
            decoder,
            display,
            visible_width: 0,
            visible_height: 0,
            coded_width: 0,
            coded_height: 0,
            frame_count: 0,
            awaiting_idr: false,
            flushed: false,
        })
    }
}
impl VideoDecoderImpl for VaapiDecoder {
    fn decode(&mut self, data: &[u8], idr_tx: &mpsc::Sender<()>) -> Result<()> {
        if self.decode_unit(data, idr_tx)? {
            self.rebuild()?;
            // The whole unit again, from the start: it opens with the parameter
            // sets the new size arrived in, which the fresh decoder needs. Once,
            // whatever it reports -- a fresh decoder has no size to change from.
            self.decode_unit(data, idr_tx)?;
        }
        self.frame_count += 1;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        vaapi_dispatch!(self, flush).map_err(|e| anyhow!("flush: {e:?}"))?;
        self.process_events()?;
        Ok(())
    }

    fn drain_one(&mut self) -> Result<bool> {
        // The flush is what makes the held pictures available as events; it
        // happens once, and then one event carrying a frame is exported per
        // call. Non-frame events (a format change) are consumed on the way
        // without counting, since they publish nothing.
        if !self.flushed {
            vaapi_dispatch!(self, flush).map_err(|e| anyhow!("flush: {e:?}"))?;
            self.flushed = true;
        }
        loop {
            match vaapi_dispatch!(self, next_event) {
                Some(DecoderEvent::FrameReady(handle)) => {
                    self.export_frame(handle)?;
                    return Ok(true);
                }
                Some(DecoderEvent::FormatChanged) => continue,
                None => return Ok(false),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::video::{Delivery, frame_channel};

    /// Frames of an IVF file, in order.
    fn ivf_frames(bytes: &[u8]) -> Vec<Vec<u8>> {
        let header_len = u16::from_le_bytes([bytes[6], bytes[7]]) as usize;
        let mut frames = Vec::new();
        let mut at = header_len;
        while at + 12 <= bytes.len() {
            let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
            at += 12;
            frames.push(bytes[at..at + len].to_vec());
            at += len;
        }
        frames
    }

    /// Five AV1 frames at `size`, from ffmpeg's test pattern.
    fn av1_stream(dir: &std::path::Path, size: &str) -> Vec<Vec<u8>> {
        let out = dir.join(format!("{size}.ivf"));
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
            ])
            .arg(format!("testsrc=size={size}:rate=30"))
            .args([
                "-frames:v",
                "5",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libaom-av1",
            ])
            .args(["-cpu-used", "8", "-usage", "realtime", "-f", "ivf"])
            .arg(&out)
            .status()
            .expect("ffmpeg");
        assert!(status.success(), "ffmpeg failed for {size}");
        ivf_frames(&std::fs::read(out).unwrap())
    }

    /// A stream that changes size partway, the way the encoder produces one: the
    /// same stream carries on after a new sequence header and a key frame.
    ///
    /// Needs a VA-API device that decodes AV1, and ffmpeg with libaom.
    #[test]
    #[ignore = "needs VA-API AV1 decode and ffmpeg"]
    fn av1_keeps_decoding_across_a_size_change() {
        let dir = std::env::temp_dir().join(format!("nesrecon-resize-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut units = av1_stream(&dir, "320x180");
        units.extend(av1_stream(&dir, "256x144"));
        let _ = std::fs::remove_dir_all(&dir);

        let (sink, source) = frame_channel(Delivery::Newest);
        let (idr_tx, _idr_rx) = mpsc::channel(1);
        let mut decoder = VaapiDecoder::new(sink, VideoCodec::AV1).unwrap();

        let mut sizes = Vec::new();
        let mut take = |sizes: &mut Vec<(u32, u32)>| {
            if let Some(DecodedFrame::DmaBuf { width, height, .. }) = source.take() {
                sizes.push((width, height));
            }
        };
        for unit in &units {
            decoder.decode(unit, &idr_tx).unwrap();
            take(&mut sizes);
        }
        while decoder.drain_one().unwrap() {
            take(&mut sizes);
        }

        let counts = source.counts();
        assert_eq!(
            counts.discarded(),
            0,
            "units discarded; frames seen {sizes:?}"
        );
        assert_eq!(sizes.last(), Some(&(256, 144)), "frames seen {sizes:?}");
    }
}
