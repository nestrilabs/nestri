// ─────────────────────────────────────────────────────────────────────────────
//  encode.rs — Vulkan Video hardware encoding + IPC transmission to neshub
//
//  A frame's path, on the game's own device:
//
//    vkCmdCopyImage(swapchain -> ring slot)     the game's queue, signals the
//                                               ring's timeline
//    ColorConverter::convert_async(slot, ...)   waits on that, compute shader
//                                               BGRA/RGB10/FP16 -> NV12/P010/YUV444
//    Encoder::encode_after(input, ...)          waits on the conversion,
//                                               Vulkan Video encode
//    IPC send to neshub
//
//  Where the game's device cannot host the encoder, it gets a device of its
//  own, and the slot is read back on the CPU and uploaded there instead.
//
//  PyroWave takes a shorter path, on the game's device only:
//
//    nespyro::Encoder::encode_after(slot, ...)  waits on the blit, compute
//                                               shaders, RGB in, packets out
//    IPC send to neshub, as a run of messages
//
//  It is never chosen by negotiation, only by a client asking for it.
//
//  Environment variables
//  ──────────────────────
//  NESCAPTURE_CODEC         "h264" | "h265" | "av1"          (default: best available)
//  NESCAPTURE_FORMAT        "yuv420" | "yuv444"              (default: yuv420)
//  NESCAPTURE_DEPTH         "8" | "10"                       (default: 8)
//  NESCAPTURE_RC            "cqp" | "cbr" | "vbr"            (default: inferred)
//  NESCAPTURE_BITRATE       Target kbps, under cbr and vbr   (default: 10000)
//  NESCAPTURE_BITRATE_MAX   Ceiling kbps, vbr only           (default: 1.5x target)
//  NESCAPTURE_QP            Constant QP, under cqp           (default: unset)
//  NESCAPTURE_FPS           Frame rate                       (default: 60)
//  NESCAPTURE_IDR_INTERVAL  Force IDR every N seconds        (default: 4)
//  NESCAPTURE_INTRA_REFRESH_SHAPE
//                           auto | rows | columns | partitions (default: auto)
//  NESCAPTURE_INTRA_REFRESH Replace periodic key frames with an intra refresh
//                           cycle. The cycle length follows from the codec,
//                           the picture and the device                (default: off)
//  NESCAPTURE_INTRA_REFRESH_QP_DELTA
//                           QP shift inside the refresh band, negative to
//                           spend bits on it                          (default: -4)
//  NESCAPTURE_TUNE          "highquality" | "lowlatency" | "ultralowlatency" | "lossless" (default: unset)
//  NESCAPTURE_IPC_PATH      Unix socket path for hub IPC     (default: /tmp/nestri-video.sock)
// ─────────────────────────────────────────────────────────────────────────────

use anyhow::Result;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixDatagram;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Instant;

use nesprotocol::v4::codec::codec_id_from_ipc;
use nesprotocol::v4::layer_ipc::{LayerFormat, LayerMessage, LayerSurfaceKey};
use nesprotocol::{
    CODEC_AV1, CODEC_H264, CODEC_H265, CODEC_KEEP, CODEC_PYROWAVE, ClientCaps, FLAG_KEYFRAME,
    FLAG_RECONFIG, MSG_CLIENT_CAPS, MSG_ENCODE_SETTINGS, MSG_IDR_REQUEST, STREAM_VIDEO,
    decode_client_caps, decode_encode_settings_ext, encode_ipc_frame,
};
use pixelforge::{
    Codec, ColorConverter, ColorConverterConfig, ColorRange, ColorSpec, EncodeBitDepth,
    EncodeConfig, EncodeContentHint, EncodeFuture, EncodeUsageHint, Encoder, EncoderTuningMode,
    InputFormat, IntraRefresh, IntraRefreshShape, OutputFormat, PixelFormat, RateControlMode,
    VideoContextBuilder,
};

// ── VkColorSpaceKHR constants ────────────────────────────────────────────────
//
// Taken from `ash` rather than written out. They were transcribed by hand once
// and two of them were wrong: HDR10 ST2084 was given the value of extended-sRGB
// linear, and extended-sRGB linear the value of Display-P3 linear. Both are HDR
// entry points, so every HDR swapchain fell through to the SDR arm and was
// converted and tagged BT.709 — a silent, total loss of the colour volume the
// workload asked for. Deriving them here means a wrong value cannot be written.
const fn colorspace(c: ash::vk::ColorSpaceKHR) -> u32 {
    c.as_raw() as u32
}
const VK_COLOR_SPACE_SRGB_NONLINEAR_KHR: u32 = colorspace(ash::vk::ColorSpaceKHR::SRGB_NONLINEAR);
const VK_COLOR_SPACE_HDR10_ST2084_EXT: u32 = colorspace(ash::vk::ColorSpaceKHR::HDR10_ST2084_EXT);
const VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT: u32 =
    colorspace(ash::vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT);
const VK_COLOR_SPACE_BT2020_LINEAR_EXT: u32 = colorspace(ash::vk::ColorSpaceKHR::BT2020_LINEAR_EXT);
const VK_COLOR_SPACE_HDR10_HLG_EXT: u32 = colorspace(ash::vk::ColorSpaceKHR::HDR10_HLG_EXT);
const VK_COLOR_SPACE_PASS_THROUGH_EXT: u32 = colorspace(ash::vk::ColorSpaceKHR::PASS_THROUGH_EXT);

/// The converter input format for a swapchain's `VkFormat`, or `None` when
/// there is no correct one.
///
/// `None` rather than a default on purpose. This used to fall back to BGRA,
/// which reads a packed 10-bit or FP16 buffer as eight-bit channels and
/// produces a stream that arrives at the right size and frame rate carrying
/// nonsense — the failure nobody notices. Refusing the frame is louder.
///
/// `A2R10G10B10_UNORM_PACK32` (58) is the notable absence, and it is reachable:
/// a WSI layer offers it as one of its HDR pairs and the compositor's dmabuf
/// list advertises it too. The converter has no red-first 10-bit input, so
/// there is nothing correct to map it to.
pub fn vk_format_to_input_format(vk_format: u32) -> Option<InputFormat> {
    match vk_format {
        44..=50 => Some(InputFormat::BGRA),
        37..=43 => Some(InputFormat::RGBA),
        // VK_FORMAT_A2B10G10R10_UNORM_PACK32
        64 => Some(InputFormat::ABGR2101010),
        // VK_FORMAT_R16G16B16A16_SFLOAT
        97 => Some(InputFormat::RGBA16F),
        _ => None,
    }
}

/// The colour space to believe, given what the swapchain says and what the
/// compositor was told.
///
/// The swapchain is the right source whenever it names a colour space. It does
/// not always: `PASS_THROUGH` means "do not convert my values" and carries no
/// colour information at all -- the surface's real colour space is declared
/// separately, to the compositor, over `wp_color_manager_v1`. A Windows title
/// turning on HDR through wine arrives exactly that way: BT.2020 PQ pixels in a
/// swapchain that says nothing.
///
/// So `PASS_THROUGH` defers and everything else does not. That distinction is
/// the whole rule: it is the one case where the swapchain is explicitly
/// declining to say, which makes it the one case where asking elsewhere is
/// reading rather than guessing.
pub fn effective_colorspace(vk_colorspace: u32, declared: Option<u32>) -> u32 {
    if vk_colorspace == VK_COLOR_SPACE_PASS_THROUGH_EXT
        && let Some(declared) = declared
    {
        return declared;
    }
    vk_colorspace
}

/// A surface colour from the compositor, as a Vulkan colour space.
///
/// Mapped into the swapchain's own vocabulary so there is one thing to reason
/// about downstream rather than two spellings of the same fact.
pub fn surface_color_to_vk(space: u8) -> u32 {
    match space {
        nesprotocol::SURFACE_COLOR_BT2020_PQ => VK_COLOR_SPACE_HDR10_ST2084_EXT,
        _ => VK_COLOR_SPACE_SRGB_NONLINEAR_KHR,
    }
}

/// What a swapchain's pixels already are, from its `VkColorSpaceKHR`.
///
/// Only the source. What the stream should be is a separate decision --
/// [`stream_spec`] -- and keeping them apart is what fixed `BT2020_LINEAR_EXT`:
/// with one fused source-to-target enum there was no arm for linear light on
/// BT.2020 primaries, so it borrowed scRGB's and took a gamut error to avoid a
/// gamma one. Now it says what it is.
///
/// Says nothing about the transfer a float buffer actually holds; see
/// [`source_spec`], which is what capture uses.
pub fn vk_colorspace_to_source_spec(vk_colorspace: u32) -> ColorSpec {
    match vk_colorspace {
        VK_COLOR_SPACE_HDR10_ST2084_EXT | VK_COLOR_SPACE_HDR10_HLG_EXT => ColorSpec::Bt2020Pq,
        // Linear, so no inverse sRGB EOTF on the way out -- applying one would
        // decode data that was never encoded.
        VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT => ColorSpec::Bt709Linear,
        VK_COLOR_SPACE_BT2020_LINEAR_EXT => ColorSpec::Bt2020Linear,
        _ => ColorSpec::Srgb,
    }
}

/// What the pixels in a capture actually are, from the colour space that was
/// declared and the format they are stored in.
///
/// The format decides the transfer function, because only an integer format
/// can carry an encoded one. A float colour buffer holds linear light: that is
/// the whole reason to spend sixteen bits a channel on it, and there is no
/// float convention that stores PQ. So a float surface declared BT.2020 PQ is
/// not PQ -- it is scRGB, which is what every Windows title turning on HDR
/// hands DXVK, and what a probe of Control's own frames measured directly:
/// components up to 2.54, which PQ has no way to represent at all.
///
/// Believing the declaration there was the bug. It made the converter do
/// matrix work only, so linear light was read as if it were already PQ and
/// every highlight clipped -- a picture that blows out to yellow rather than
/// one that looks merely wrong.
///
/// The declaration still decides the primaries, since that part it can say.
pub fn source_spec(vk_colorspace: u32, input_fmt: InputFormat) -> ColorSpec {
    let declared = vk_colorspace_to_source_spec(vk_colorspace);
    if !matches!(input_fmt, InputFormat::RGBA16F) {
        return declared;
    }
    match declared {
        // Already linear, and already says which primaries.
        ColorSpec::Bt709Linear | ColorSpec::Bt2020Linear => declared,
        // PQ or sRGB over float samples. scRGB is the only thing this is in
        // practice, and scRGB is BT.709 primaries with a linear transfer.
        ColorSpec::Bt2020Pq | ColorSpec::Srgb => ColorSpec::Bt709Linear,
    }
}

/// What to encode a given source as.
///
/// Video has no way to record that it holds linear light, so neither linear
/// space can be a target -- [`ColorSpec::is_encodable`] says as much. Anything
/// wide or linear goes out as HDR10; everything else stays SDR.
pub fn stream_spec(source: ColorSpec) -> ColorSpec {
    match source {
        ColorSpec::Srgb => ColorSpec::Srgb,
        ColorSpec::Bt709Linear | ColorSpec::Bt2020Linear | ColorSpec::Bt2020Pq => {
            ColorSpec::Bt2020Pq
        }
    }
}

/// The converter configuration for one capture.
///
/// One place decides source, target and range, and the colour description the
/// encoder declares is then derived from this same value rather than matched
/// separately -- so the matrix the shader applies and the one the VUI announces
/// cannot disagree.
pub fn converter_config(
    width: u32,
    height: u32,
    input_fmt: InputFormat,
    out_fmt: OutputFormat,
    vk_colorspace: u32,
) -> ColorConverterConfig {
    let source = source_spec(vk_colorspace, input_fmt);
    ColorConverterConfig::new(
        width,
        height,
        input_fmt,
        out_fmt,
        source,
        stream_spec(source),
        // Capture is always full-range, and the description derived from this
        // config says so. A limited-range tag over full-range samples is
        // expanded again by the decoder.
        ColorRange::Full,
    )
}

pub fn output_format(pixel_fmt: PixelFormat, bit_depth: EncodeBitDepth) -> OutputFormat {
    match (pixel_fmt, bit_depth) {
        (PixelFormat::Yuv420, EncodeBitDepth::Eight) => OutputFormat::NV12,
        (PixelFormat::Yuv420, EncodeBitDepth::Ten) => OutputFormat::P010,
        (PixelFormat::Yuv444, EncodeBitDepth::Eight) => OutputFormat::YUV444,
        (PixelFormat::Yuv444, EncodeBitDepth::Ten) => OutputFormat::YUV444P10,
        _ => OutputFormat::NV12,
    }
}

// ── Captured frame (sent from present.rs to encoder thread) ──────────────────

pub struct CapturedFrame {
    /// Which device this frame's slot belongs to.
    ///
    /// The encoder thread needs it to reach the fence and the exported fd: it
    /// now does the waiting that a separate capture thread used to do, and that
    /// work is per-device.
    pub ds_key: usize,
    pub width: u32,
    pub height: u32,
    pub vk_format: u32,
    pub vk_colorspace: u32,
    /// When the game presented this frame. Carried all the way to the wire so
    /// the timestamp describes the frame rather than the encoder's backlog.
    pub present_time: Instant,
    /// Reserves the capture ring slot this frame lives in. Dropping
    /// the frame — encoded, skipped, or abandoned — returns the slot, so the
    /// present hook can never blit over a buffer the encoder is still reading.
    pub slot: Option<crate::slots::SlotGuard>,
    /// On a device the encoder shares, the timeline point the slot's blit
    /// signals. `None` when the frame has to be waited for on the CPU.
    pub blit: Option<pixelforge::TimelinePoint>,
}

/// An encode in flight, with the time of the present it came from.
/// Where each media thread last got to, and when.
///
/// A freeze with nothing in the log is the worst shape a fault can take: the
/// capture layer stops, the session stays up, and no counter moves. Both media
/// threads are serial and both have a step that can wait indefinitely -- the
/// encoder thread blocks handing a frame to a full channel, and the IPC thread
/// blocks awaiting an encode. Neither can report being stuck, because being
/// stuck is precisely not reaching the next line.
///
/// So each says where it is and when it got there, and something else does the
/// noticing.
#[derive(Default)]
struct Progress {
    /// Milliseconds since the process epoch at the last step.
    at_ms: AtomicU64,
    /// Which step, as an index into `STEPS`.
    step: AtomicU32,
}

/// The steps a media thread can be waiting in, named for the log.
const STEPS: [&str; 13] = [
    "starting",
    "waiting for a captured frame",
    "encoding",
    "handing the encoded frame on",
    "awaiting the encoder",
    "writing to the socket",
    "waiting for an encoded frame",
    "offering a captured frame",
    "in the present hook",
    "presenting, in the driver",
    "holding to the target rate",
    "back in the game, not presenting",
    "acquiring an image, in the driver",
];

/// What the device looks like, asked for when a stall is noticed.
///
/// Where a thread is says what it is waiting for; this says whether the GPU is
/// still getting through the work in front of it, which the thread cannot.
type StallProbe = Arc<std::sync::Mutex<Option<Box<dyn Fn() -> String + Send>>>>;

/// Where the game's present thread is, as far as this layer can see it.
///
/// The capture watchdog says frames stopped arriving; this says whether the
/// game is stuck inside a call of ours, inside the driver below us, or simply
/// stopped calling. Those three need looking for in three different places.
#[derive(Debug, Clone, Copy)]
pub enum PresentStep {
    InHook = 8,
    Presenting = 9,
    Holding = 10,
    InGame = 11,
    Acquiring = 12,
}

impl Progress {
    fn note(&self, epoch: Instant, step: u32) {
        self.at_ms
            .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
        self.step.store(step, Ordering::Relaxed);
    }

    /// How long this thread has been where it is, and what it is doing.
    fn stalled_for(&self, epoch: Instant) -> (u64, &'static str) {
        let at = self.at_ms.load(Ordering::Relaxed);
        let now = epoch.elapsed().as_millis() as u64;
        let step = self.step.load(Ordering::Relaxed) as usize;
        (
            now.saturating_sub(at),
            STEPS.get(step).copied().unwrap_or("unknown"),
        )
    }
}

/// Say where the media threads are if either stops moving.
///
/// Warn rather than error: a stall is not necessarily fatal and may clear.
/// Once per thread per stall, not once a second, because a frozen pipeline
/// would otherwise fill the log with the same line and bury whatever else is
/// still being said.
fn spawn_stall_watchdog(
    epoch: Instant,
    present: Arc<Progress>,
    capture: Arc<Progress>,
    encoder: Arc<Progress>,
    ipc: Arc<Progress>,
    probe: StallProbe,
    shutdown: Arc<AtomicBool>,
) {
    const STALL_MS: u64 = 2_000;
    let _ = thread::Builder::new()
        .name("nescapture-watchdog".into())
        .spawn(move || {
            let mut said = [false; 4];
            while !shutdown.load(Ordering::Relaxed) {
                thread::sleep(std::time::Duration::from_millis(500));
                // Upstream first: the game's present thread, then capture, then
                // the two after it. Each stopping makes everything after it look
                // idle rather than stuck.
                for (i, (name, p)) in [
                    ("present", &present),
                    ("capture", &capture),
                    ("encoder", &encoder),
                    ("ipc", &ipc),
                ]
                .iter()
                .enumerate()
                {
                    let (stalled, step) = p.stalled_for(epoch);
                    if stalled >= STALL_MS {
                        if !said[i] {
                            log::warn!("{name} thread has not moved for {stalled} ms, {step}");
                            // Once per stall, from the first thread to report
                            // it: the state is the device's, not the thread's.
                            if !said.iter().any(|&s| s)
                                && let Ok(probe) = probe.lock()
                                && let Some(f) = probe.as_ref()
                            {
                                log::warn!("at the stall: {}", f());
                            }
                            said[i] = true;
                        }
                    } else if said[i] {
                        log::warn!("{name} thread moving again after a stall");
                        said[i] = false;
                    }
                }
            }
        });
}

struct EncodedFrame {
    future: Pending,
    present_time: Instant,
    /// The frame's own size, for the IPC header. It used to be the size the
    /// pipeline was created at, which a game changing resolution left stale.
    width: u32,
    height: u32,
}

/// An encode in flight, from whichever encoder took the frame.
enum Pending {
    Hw(EncodeFuture),
    Pyro(nespyro::EncodeFuture),
}

pub enum FrameSource {
    /// A slot image on the game's own device, read in place once `blit` is
    /// reached.
    Shared {
        image: ash::vk::Image,
        blit: pixelforge::TimelinePoint,
    },
    Pixels(Vec<u8>),
}
// ── Codec probing ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwCodec {
    H264,
    H265,
    AV1,
}

impl HwCodec {
    fn to_pixelforge(self) -> Codec {
        match self {
            Self::H264 => Codec::H264,
            Self::H265 => Codec::H265,
            Self::AV1 => Codec::AV1,
        }
    }

    fn to_protocol_codec(self) -> u8 {
        match self {
            Self::H264 => CODEC_H264,
            Self::H265 => CODEC_H265,
            Self::AV1 => CODEC_AV1,
        }
    }
}

/// What the stream is being encoded as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamCodec {
    /// A Vulkan Video codec, through pixelforge.
    Hw(HwCodec),
    /// PyroWave, through nespyro: the LAN codec, used only when a client asks.
    PyroWave,
}

impl StreamCodec {
    fn to_protocol_codec(self) -> u8 {
        match self {
            Self::Hw(c) => c.to_protocol_codec(),
            Self::PyroWave => CODEC_PYROWAVE,
        }
    }
}

/// The protocol id of what is being encoded, or `CODEC_KEEP` for nothing.
fn protocol_codec(codec: Option<StreamCodec>) -> u8 {
    codec.map_or(CODEC_KEEP, StreamCodec::to_protocol_codec)
}

/// What a PyroWave request named, kept across rebuilds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PyroSettings {
    pub kbps: u32,
    /// One of `nesprotocol::pyrowave::CHROMA_*`.
    pub chroma: u8,
    /// Largest packet the hub can carry in one datagram.
    pub packet_size: u16,
}

/// A PyroWave request, as the command socket delivered it, checked.
///
/// The hub fills in the rate and the packet size before forwarding, so a
/// request missing either did not come through one; it is refused rather
/// than encoded at a guess. `pyro_available` is whether this device has a
/// nespyro context at all.
fn pyro_request(
    settings: &nesprotocol::EncodeSettings,
    pyro_available: bool,
) -> Result<PyroSettings, String> {
    if !pyro_available {
        return Err("PyroWave runs only on the game's own device, and this is not one".into());
    }
    if settings.rate_control != nesprotocol::RC_CBR || settings.value == 0 {
        return Err("a PyroWave request needs a rate".into());
    }
    let packet_size = settings
        .packet_size
        .ok_or("a PyroWave request needs a packet size")?;
    if usize::from(packet_size) < MIN_PYRO_PACKET {
        return Err(format!(
            "a {packet_size}-byte packet is below the {MIN_PYRO_PACKET} the packetizer takes"
        ));
    }
    let chroma = settings.chroma.unwrap_or(nesprotocol::pyrowave::CHROMA_420);
    if !matches!(
        chroma,
        nesprotocol::pyrowave::CHROMA_420 | nesprotocol::pyrowave::CHROMA_444
    ) {
        return Err(format!("unknown chroma format {chroma}"));
    }
    Ok(PyroSettings {
        kbps: settings.value,
        chroma,
        packet_size,
    })
}

/// nespyro's floor on a packet: a block header and something after it.
const MIN_PYRO_PACKET: usize = 64;

fn probe_any() -> Option<(HwCodec, pixelforge::VideoContext)> {
    probe_specific(HwCodec::AV1)
        .or_else(|| probe_specific(HwCodec::H265))
        .or_else(|| probe_specific(HwCodec::H264))
}

fn probe_specific(codec: HwCodec) -> Option<(HwCodec, pixelforge::VideoContext)> {
    let ctx = crate::shared::creating_own_device(|| {
        VideoContextBuilder::new()
            .app_name("nescapture")
            .enable_validation(false)
            .require_encode(codec.to_pixelforge())
            .build()
    })
    .ok()?;
    if ctx.supports_encode(codec.to_pixelforge()) {
        log::info!("hardware {:?} encode available", codec);
        Some((codec, ctx))
    } else {
        None
    }
}

fn resolve_codec(requested: Option<&str>) -> Option<(HwCodec, pixelforge::VideoContext)> {
    match requested {
        Some("av1") => probe_specific(HwCodec::AV1).or_else(|| {
            log::warn!("AV1 unavailable — falling back to H.264");
            probe_specific(HwCodec::H264)
        }),
        Some("h265" | "hevc") => probe_specific(HwCodec::H265).or_else(|| {
            log::warn!("H.265 unavailable — falling back to H.264");
            probe_specific(HwCodec::H264)
        }),
        Some("h264" | "avc") => probe_specific(HwCodec::H264),
        Some(other) => {
            log::warn!("unknown NESCAPTURE_CODEC={other} — probing best available");
            probe_any()
        }
        None => probe_any(),
    }
}

/// The codec to use on a context that already exists: the one asked for if
/// it can, falling back the way [`resolve_codec`] does.
/// What this device can encode, in the same shape the client sends.
///
/// Ten bits is offered for everything but H.264, which matches
/// [`depth_for_codec`]: the encoder refuses ten-bit H.264, so advertising it
/// would let a negotiation settle on something that is then quietly downgraded.
///
/// PyroWave is in it when nespyro is: [`ClientCaps::best`] never picks it, so
/// it is there to describe the host, not to steer the negotiation.
fn host_caps(ctx: Option<&pixelforge::VideoContext>, pyro: bool) -> ClientCaps {
    let mut caps = ClientCaps::empty();
    if pyro {
        caps = caps
            .with(CODEC_PYROWAVE, nesprotocol::DEPTH_8)
            .with(CODEC_PYROWAVE, nesprotocol::DEPTH_10);
    }
    let Some(ctx) = ctx else {
        return caps;
    };
    for (codec, id) in [
        (HwCodec::AV1, nesprotocol::CODEC_AV1),
        (HwCodec::H265, nesprotocol::CODEC_H265),
        (HwCodec::H264, nesprotocol::CODEC_H264),
    ] {
        if !ctx.supports_encode(codec.to_pixelforge()) {
            continue;
        }
        caps = caps.with(id, nesprotocol::DEPTH_8);
        if codec != HwCodec::H264 {
            caps = caps.with(id, nesprotocol::DEPTH_10);
        }
    }
    caps
}

/// The codec this host should switch to for `client`, if any.
///
/// `None` means "keep what you are doing", which covers three cases that want
/// the same answer: a client that said nothing, a client sharing nothing with
/// this encoder, and a negotiation that landed where the encoder already is.
fn negotiated(
    client: ClientCaps,
    host: ClientCaps,
    forced: Option<&str>,
) -> Option<(HwCodec, EncodeBitDepth)> {
    let (codec_id, depth_id) = client.best(host)?;
    let codec = match codec_id {
        nesprotocol::CODEC_AV1 => HwCodec::AV1,
        nesprotocol::CODEC_H265 => HwCodec::H265,
        _ => HwCodec::H264,
    };
    let depth = if depth_id == nesprotocol::DEPTH_10 {
        EncodeBitDepth::Ten
    } else {
        EncodeBitDepth::Eight
    };

    // An operator who names a codec gets that codec. Second-guessing an
    // explicit setting is worse than sending something undecodable, because
    // the undecodable case is visible and this would not be -- but it is worth
    // saying out loud, since the result is a black screen at the far end.
    if let Some(name) = forced {
        let wanted = match name {
            "av1" => Some(nesprotocol::CODEC_AV1),
            "h265" | "hevc" => Some(nesprotocol::CODEC_H265),
            "h264" | "avc" => Some(nesprotocol::CODEC_H264),
            _ => None,
        };
        if let Some(wanted) = wanted {
            if !client.supports_codec(wanted) {
                log::warn!(
                    "NESCAPTURE_CODEC={name} is set and this client cannot decode it; \
                     sending it anyway, which the client will not be able to show"
                );
            }
            // The depth may still follow the negotiation: it is not what was
            // pinned. The codec stays whatever the operator named, which
            // `resolve_codec_on` has already applied.
            return None;
        }
    }

    Some((codec, depth))
}

fn resolve_codec_on(ctx: &pixelforge::VideoContext, requested: Option<&str>) -> Option<HwCodec> {
    let has = |c: HwCodec| ctx.supports_encode(c.to_pixelforge());
    let best = || {
        [HwCodec::AV1, HwCodec::H265, HwCodec::H264]
            .into_iter()
            .find(|&c| has(c))
    };
    match requested {
        Some("av1") if has(HwCodec::AV1) => Some(HwCodec::AV1),
        Some("h265" | "hevc") if has(HwCodec::H265) => Some(HwCodec::H265),
        Some("h264" | "avc") => has(HwCodec::H264).then_some(HwCodec::H264),
        Some("av1" | "h265" | "hevc") => {
            log::warn!("{} unavailable — falling back to H.264", requested.unwrap());
            has(HwCodec::H264).then_some(HwCodec::H264)
        }
        Some(other) => {
            log::warn!("unknown NESCAPTURE_CODEC={other} — probing best available");
            best()
        }
        None => best(),
    }
}

// ── Rate control ──────────────────────────────────────────────────────────────

/// The bitrate used when nothing asks for one.
const DEFAULT_BITRATE_KBPS: u32 = 10_000;

/// How the encoder decides what a frame may spend.
///
/// One value rather than the pair of `Option`s this used to be. The pair could
/// say "both" and "neither", and an encoder can be built for neither of those;
/// the mode was carried by which of the two happened to be set, which left
/// nowhere to put a second number when a mode needed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateControl {
    /// Constant quality. Frame size follows the content, unbounded.
    Cqp { qp: u32 },
    /// Constant bitrate: every frame is pushed toward the same size.
    Cbr { kbps: u32 },
    /// Variable bitrate: `target_kbps` on average, with frames that need it
    /// allowed up to `max_kbps`.
    Vbr { target_kbps: u32, max_kbps: u32 },
}

impl RateControl {
    /// The target in kbps, or `None` under constant QP, which has no bitrate.
    fn target_kbps(self) -> Option<u32> {
        match self {
            Self::Cqp { .. } => None,
            Self::Cbr { kbps } => Some(kbps),
            Self::Vbr { target_kbps, .. } => Some(target_kbps),
        }
    }

    /// The same mode, aimed at `kbps`.
    ///
    /// VBR keeps its ceiling. The ceiling describes what the path can carry,
    /// which is not a function of what the encode is currently aiming at --
    /// scaling it with the target would shrink the headroom at exactly the
    /// moment the target dropped because frames were being lost.
    ///
    /// Constant QP becomes constant bitrate, because there is no target inside
    /// it to move: a caller asking for one is asking for a mode that has one.
    fn retargeted(self, kbps: u32) -> Self {
        match self {
            Self::Cqp { .. } | Self::Cbr { .. } => Self::Cbr { kbps },
            Self::Vbr { max_kbps, .. } => Self::Vbr {
                target_kbps: kbps,
                max_kbps,
            },
        }
    }
}

impl std::fmt::Display for RateControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cqp { qp } => write!(f, "QP {qp}"),
            Self::Cbr { kbps } => write!(f, "CBR {kbps} kbps"),
            Self::Vbr {
                target_kbps,
                max_kbps,
            } => write!(f, "VBR {target_kbps} kbps, up to {max_kbps}"),
        }
    }
}

/// Bits per second from kilobits, saturating. The encoder's unit is bits; the
/// environment's is kilobits, because that is the unit a bitrate is quoted in.
fn bps(kbps: u32) -> u32 {
    kbps.saturating_mul(1_000)
}

/// The ceiling a VBR encode gets when it is not given one: half again the
/// target. Enough headroom that a scene change is coded rather than smeared,
/// and still a bound the path can be planned around -- which is the whole
/// reason to name a ceiling instead of leaving the encode unbounded.
fn default_ceiling_kbps(target_kbps: u32) -> u32 {
    // Divided before multiplied so a target near the top of the range
    // saturates instead of wrapping. A wrapped ceiling is a *small* one, and a
    // small ceiling silently throttles the encode -- the one failure here that
    // would not look like a failure.
    (target_kbps / 2).saturating_mul(3).max(target_kbps)
}

/// Resolve the rate control from what the environment said.
///
/// Pure, and takes the parsed values rather than reading them, so the decision
/// can be tested without a process-wide environment.
///
/// `rc` is authoritative when it names a mode this understands. When it does
/// not -- unset, or a word this does not know -- the mode is inferred the way
/// it was before the variable existed: a QP means constant QP, anything else
/// means a bitrate. That fallback is what keeps every configuration written
/// before this working unchanged.
fn resolve_rate_control(
    rc: Option<&str>,
    qp: Option<u32>,
    bitrate_kbps: Option<u32>,
    max_kbps: Option<u32>,
) -> RateControl {
    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Cqp,
        Cbr,
        Vbr,
    }

    let named = match rc.map(str::trim) {
        None => None,
        Some(s) if s.eq_ignore_ascii_case("cqp") => Some(Mode::Cqp),
        Some(s) if s.eq_ignore_ascii_case("cbr") => Some(Mode::Cbr),
        Some(s) if s.eq_ignore_ascii_case("vbr") => Some(Mode::Vbr),
        Some(other) => {
            log::warn!(
                "NESCAPTURE_RC={other:?} is not a rate control mode \
                 (cqp, cbr or vbr) — choosing one from the other settings"
            );
            None
        }
    };

    let mode = named.unwrap_or(if qp.is_some() { Mode::Cqp } else { Mode::Cbr });

    if mode != Mode::Vbr && max_kbps.is_some() {
        log::warn!("NESCAPTURE_BITRATE_MAX is a VBR ceiling and this encode is not VBR — ignored");
    }

    let target = bitrate_kbps.unwrap_or(DEFAULT_BITRATE_KBPS);

    match mode {
        Mode::Cqp => match qp {
            Some(qp) => RateControl::Cqp { qp },
            // Inventing a QP would encode at a quality nobody chose, and
            // constant quality is the one mode where that number *is* the
            // setting. Say what happened and encode at a bitrate instead.
            None => {
                log::warn!(
                    "NESCAPTURE_RC=cqp needs a NESCAPTURE_QP to hold constant — \
                     encoding at {target} kbps instead"
                );
                RateControl::Cbr { kbps: target }
            }
        },
        Mode::Cbr => RateControl::Cbr { kbps: target },
        Mode::Vbr => {
            let max = match max_kbps {
                Some(m) if m < target => {
                    log::warn!(
                        "NESCAPTURE_BITRATE_MAX={m} is below the {target} kbps target, \
                         which is not a ceiling — raising it to the target"
                    );
                    target
                }
                Some(m) => m,
                None => default_ceiling_kbps(target),
            };
            RateControl::Vbr {
                target_kbps: target,
                max_kbps: max,
            }
        }
    }
}

// ── Pipeline config ───────────────────────────────────────────────────────────

pub struct PipelineConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub rate_control: RateControl,
    pub idr_interval: u32,
    pub encoder_tuning_mode: EncoderTuningMode,
    pub pixel_format: PixelFormat,
    pub codec_request: Option<String>,
    pub ipc_path: std::path::PathBuf,
    pub physical_device: Option<ash::vk::PhysicalDevice>,
}
impl PipelineConfig {
    pub fn from_env(width: u32, height: u32) -> Option<Self> {
        let pixel_format = match std::env::var("NESCAPTURE_FORMAT").as_deref() {
            Ok("yuv444") => PixelFormat::Yuv444,
            _ => PixelFormat::Yuv420,
        };

        let ipc_path = std::env::var("NESCAPTURE_IPC_PATH")
            .unwrap_or_else(|_| "/tmp/nestri-video.sock".to_string())
            .into();

        let encoder_tuning_mode = match std::env::var("NESCAPTURE_TUNE").as_deref() {
            Ok("highquality") => EncoderTuningMode::HighQuality,
            Ok("lowlatency") => EncoderTuningMode::LowLatency,
            Ok("ultralowlatency") => EncoderTuningMode::UltraLowLatency,
            Ok("lossless") => EncoderTuningMode::Lossless,
            _ => EncoderTuningMode::Default,
        };

        Some(Self {
            width,
            height,
            fps: env_u64("NESCAPTURE_FPS", 60) as u32,
            rate_control: resolve_rate_control(
                std::env::var("NESCAPTURE_RC").ok().as_deref(),
                env_opt_u32("NESCAPTURE_QP"),
                env_opt_u32("NESCAPTURE_BITRATE"),
                env_opt_u32("NESCAPTURE_BITRATE_MAX"),
            ),
            idr_interval: (env_u64("NESCAPTURE_FPS", 60) * env_u64("NESCAPTURE_IDR_INTERVAL", 4))
                as u32,
            encoder_tuning_mode,
            pixel_format,
            codec_request: std::env::var("NESCAPTURE_CODEC").ok(),
            ipc_path,
            physical_device: None,
        })
    }
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// A setting that has no default, so that "unset" and "set to something
/// unreadable" can be told apart from a value.
fn env_opt_u32(key: &str) -> Option<u32> {
    let raw = std::env::var(key).ok()?;
    match raw.trim().parse() {
        Ok(v) => Some(v),
        Err(_) => {
            log::warn!("{key}={raw:?} is not a number — ignored");
            None
        }
    }
}

// ── Pipeline handle ───────────────────────────────────────────────────────────

pub struct PipelineHandle {
    frame_tx: mpsc::SyncSender<CapturedFrame>,
    /// The encoder thread, which owns every pixelforge object. On a shared
    /// device those are objects on the game's device, so the game's
    /// vkDestroyDevice has to wait for this thread first. See [`Self::finish`].
    encoder_thread: Option<thread::JoinHandle<()>>,
    capture_progress: Arc<Progress>,
    present_progress: Arc<Progress>,
    stall_probe: StallProbe,
    progress_epoch: Instant,
    idr_requested: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    pub capture_fps: Arc<AtomicU32>,
    pub encode_avg_ms: Arc<AtomicU32>,
    pub capture_ms: Arc<AtomicU32>,
    pub dropped_frames: Arc<AtomicU32>,
    pub present_attempts: Arc<AtomicU32>,
    pub capture_attempts: Arc<AtomicU32>,
    /// Where each present's time went, split three ways. Diagnostic.
    pub timing: Arc<crate::timing::PresentTiming>,
}

/// The encoders the game's own device was set up for.
pub struct SharedEncoders {
    pub video: Option<pixelforge::VideoContext>,
    pub pyro: Option<nespyro::Context>,
}

impl PipelineHandle {
    /// Build the pipeline, on `shared` when given: contexts on the game's own
    /// device. Without them the encoder gets a device of its own, which hosts
    /// Vulkan Video only.
    pub fn new(config: PipelineConfig, shared: Option<SharedEncoders>) -> Result<Self, String> {
        let (codec, ctx, pyro_ctx) = match shared {
            Some(SharedEncoders { video, pyro }) => {
                let codec = video
                    .as_ref()
                    .and_then(|ctx| resolve_codec_on(ctx, config.codec_request.as_deref()));
                if codec.is_none() && pyro.is_none() {
                    return Err("no encoder on the game's device".into());
                }
                (codec, video, pyro)
            }
            None => {
                let (codec, ctx) = resolve_codec(config.codec_request.as_deref())
                    .ok_or_else(|| "no hardware video encoder found on this GPU".to_string())?;
                (Some(codec), Some(ctx), None)
            }
        };
        if codec.is_none() {
            log::warn!(
                "no hardware video encoder on this GPU; nothing is encoded until a client asks \
                 for PyroWave"
            );
        }
        let device_caps = host_caps(ctx.as_ref(), pyro_ctx.is_some());
        let pyro_available = pyro_ctx.is_some();
        // The surface colour as the compositor last stated it, for the clients.
        // They need it for two things the host cannot do for them: picking a
        // swapchain that reads the values the right way, and telling their own
        // compositor how bright the picture goes.
        let declared_surface: Arc<std::sync::Mutex<Option<nesprotocol::SurfaceColor>>> =
            Arc::new(std::sync::Mutex::new(None));
        // The colour space capture resolved for the frames it is encoding.
        //
        // Not the same thing as the compositor's declaration, and this is the
        // one to send: the swapchain has the last word wherever it names a
        // space, and only a pass-through one defers. A game leaving HDR gets a
        // plain sRGB swapchain, which says so outright -- while the
        // compositor's view of the surface may not have caught up, or may
        // never, if the client dropped the object rather than unsetting it.
        // `u32::MAX` until the first frame has been encoded.
        let stream_colorspace = Arc::new(AtomicU32::new(u32::MAX));
        // What the compositor says the surface is, for the frames whose
        // swapchain declines to say. `u32::MAX` until it has said anything;
        // see `effective_colorspace`.
        let declared_colorspace = Arc::new(AtomicU32::new(u32::MAX));

        // One deep. The frame in it is now an unwaited blit rather than an
        // exported buffer, and the ring's four slots are already the
        // backpressure — a second layer of queue only adds latency.
        let (frame_tx, frame_rx) = mpsc::sync_channel::<CapturedFrame>(1);
        let (encoded_tx, encoded_rx) = mpsc::sync_channel::<EncodedFrame>(2);
        let (reconfig_tx, reconfig_rx) = mpsc::channel::<EncodeSettingsChange>();
        let shutdown = Arc::new(AtomicBool::new(false));
        let progress_epoch = Instant::now();
        let encoder_progress = Arc::new(Progress::default());
        let ipc_progress = Arc::new(Progress::default());
        let capture_progress = Arc::new(Progress::default());
        let present_progress = Arc::new(Progress::default());
        present_progress.note(progress_epoch, PresentStep::InGame as u32);
        let stall_probe: StallProbe = Arc::default();
        spawn_stall_watchdog(
            progress_epoch,
            present_progress.clone(),
            capture_progress.clone(),
            encoder_progress.clone(),
            ipc_progress.clone(),
            stall_probe.clone(),
            shutdown.clone(),
        );
        let idr_requested = Arc::new(AtomicBool::new(false));
        let capture_fps = Arc::new(AtomicU32::new(0));
        let encode_avg_ms = Arc::new(AtomicU32::new(0));
        let capture_ms = Arc::new(AtomicU32::new(0));
        let dropped_frames = Arc::new(AtomicU32::new(0));
        let present_attempts = Arc::new(AtomicU32::new(0));
        let capture_attempts = Arc::new(AtomicU32::new(0));
        let timing = Arc::new(crate::timing::PresentTiming::default());
        let current_codec = Arc::new(AtomicU8::new(protocol_codec(codec.map(StreamCodec::Hw))));
        let needs_reconfig_flag = Arc::new(AtomicBool::new(false));

        let enc_shutdown = shutdown.clone();
        let ipc_shutdown = shutdown.clone();

        let enc_cfg = EncoderConfig {
            width: config.width,
            height: config.height,
            fps: config.fps,
            rate_control: config.rate_control,
            idr_interval: config.idr_interval,
            encoder_tuning_mode: config.encoder_tuning_mode,
            pixel_format: config.pixel_format,
            codec: codec.map(StreamCodec::Hw),
            ctx,
            pyro_ctx,
            pyro: None,
            idr_requested: idr_requested.clone(),
            reconfig_rx,
            current_codec: current_codec.clone(),
            wanted_depth_override: None,
            declared_colorspace: declared_colorspace.clone(),
            stream_colorspace: stream_colorspace.clone(),
            needs_reconfig_flag: needs_reconfig_flag.clone(),
            capture_ms: capture_ms.clone(),
        };
        let enc_progress = encoder_progress.clone();
        let progress_base = progress_epoch;
        let encoder_thread = thread::Builder::new()
            .name("nescapture-encoder".into())
            .spawn(move || {
                encoder_thread(
                    enc_cfg,
                    frame_rx,
                    encoded_tx,
                    enc_shutdown,
                    progress_base,
                    enc_progress,
                )
            })
            .map_err(|e| format!("spawn encoder: {e}"))?;
        let encoder_thread = Some(encoder_thread);

        let ipc_path = config.ipc_path.clone();
        let ipc_cfg = IpcConfig {
            ipc_path: config.ipc_path,
            current_codec: current_codec.clone(),
            needs_reconfig_flag: needs_reconfig_flag,
            encode_ms: encode_avg_ms.clone(),
            dropped: dropped_frames.clone(),
            idr_requested: idr_requested.clone(),
            epoch: Instant::now(),
            reconfig_tx: reconfig_tx.clone(),
        };
        let ipc_prog = ipc_progress.clone();
        thread::Builder::new()
            .name("nescapture-ipc".into())
            .spawn(move || {
                ipc_send_thread(ipc_cfg, encoded_rx, ipc_shutdown, progress_base, ipc_prog)
            })
            .map_err(|e| format!("spawn ipc: {e}"))?;

        // Spawn periodic stats sender
        let stats_ipc = ipc_path.with_file_name("nestri-stats.sock");
        let stats_cap_fps = capture_fps.clone();
        let stats_enc_ms = encode_avg_ms.clone();
        let stats_cap_ms = capture_ms.clone();
        let stats_drop = dropped_frames.clone();
        let stats_shutdown = shutdown.clone();
        let pa = present_attempts.clone();
        let ca = capture_attempts.clone();
        let stats_timing = timing.clone();
        let stats_surface = declared_surface.clone();
        let stats_stream_colour = stream_colorspace.clone();
        thread::Builder::new()
            .name("nescapture-stats".into())
            .spawn(move || {
                stats_sender_thread(
                    stats_cap_fps,
                    stats_enc_ms,
                    stats_cap_ms,
                    stats_drop,
                    pa,
                    ca,
                    stats_timing,
                    stats_surface,
                    stats_stream_colour,
                    stats_ipc,
                    stats_shutdown,
                )
            })
            .map_err(|e| format!("spawn stats: {e}"))?;

        // Spawn IDR command listener (separate thread, blocks on recv)
        let idr_thread = idr_requested.clone();
        let declared_listener = declared_colorspace.clone();
        let surface_listener = declared_surface.clone();
        // What this device can encode, worked out once here where the context
        // is, so the listener answers a capability message without needing one.
        let listener_host_caps = device_caps;
        let listener_forced = config.codec_request.clone();
        thread::Builder::new()
            .name("nescapture-idr".into())
            .spawn(move || {
                let cmd_path = std::path::PathBuf::from("/tmp/nescapture-cmd.sock");
                let _ = std::fs::remove_file(&cmd_path);
                let sock = match std::os::unix::net::UnixDatagram::bind(&cmd_path) {
                    Ok(s) => {
                        let _ = std::fs::set_permissions(
                            &cmd_path,
                            std::os::unix::fs::PermissionsExt::from_mode(0o666),
                        );
                        log::info!("cmd listener on {}", cmd_path.display());
                        s
                    }
                    Err(e) => {
                        log::warn!("cmd socket bind failed: {e}");
                        return;
                    }
                };
                let mut buf = [0u8; 128];
                loop {
                    match sock.recv(&mut buf) {
                        Ok(1) if buf[0] == MSG_IDR_REQUEST => {
                            log::info!("IDR requested by client");
                            idr_thread.store(true, Ordering::Relaxed);
                        }
                        Ok(n) if n >= 2 && buf[0] == nesprotocol::MSG_SURFACE_COLOR => {
                            match nesprotocol::decode_surface_color(&buf[1..n]) {
                                Some(colour) => {
                                    let vk = surface_color_to_vk(colour.space);
                                    if let Ok(mut slot) = surface_listener.lock() {
                                        *slot = Some(colour);
                                    }
                                    let previous =
                                        declared_listener.swap(vk, Ordering::Relaxed);
                                    if previous != vk {
                                        // The mastering numbers go out with it:
                                        // they are not applied yet, and whether
                                        // wine even supplies any decides
                                        // whether applying them is worth
                                        // anything. All zero means it said
                                        // nothing.
                                        log::info!(
                                            "the compositor says this surface is {:?}, mastered at max_cll={} max_fall={} luminance={}..{}",
                                            ash::vk::ColorSpaceKHR::from_raw(vk as i32),
                                            colour.max_cll,
                                            colour.max_fall,
                                            colour.min_luminance,
                                            colour.max_luminance
                                        );
                                    }
                                }
                                None => log::warn!(
                                    "unreadable surface colour from the compositor ({} bytes)",
                                    n - 1
                                ),
                            }
                        }
                        Ok(n) if n >= 2 && buf[0] == MSG_CLIENT_CAPS => {
                            let Some(client) = decode_client_caps(&buf[1..n]) else {
                                log::warn!("unreadable client capabilities ({} bytes)", n - 1);
                                continue;
                            };
                            match negotiated(client, listener_host_caps, listener_forced.as_deref())
                            {
                                Some((codec, depth)) => {
                                    log::info!(
                                        "client decodes {:#08b}; {codec:?} {depth:?} is the best \
                                         both ends can do",
                                        client.bits()
                                    );
                                    let change = EncodeSettingsChange {
                                        codec: Some(StreamCodec::Hw(codec)),
                                        rate_control_mode: None,
                                        value: 0,
                                        bit_depth: Some(depth),
                                        pyro: None,
                                    };
                                    if reconfig_tx.send(change).is_err() {
                                        log::warn!(
                                            "reconfig channel closed, stopping cmd listener"
                                        );
                                        break;
                                    }
                                }
                                None => log::info!(
                                    "client decodes {:#08b}, which shares nothing with this \
                                     encoder; leaving the stream alone",
                                    client.bits()
                                ),
                            }
                        }
                        Ok(n) if n >= 2 && buf[0] == MSG_ENCODE_SETTINGS => {
                            if let Some(settings) = decode_encode_settings_ext(&buf[1..n]) {
                                let (codec_id, rc, value, depth) = (
                                    settings.codec,
                                    settings.rate_control,
                                    settings.value,
                                    settings.bit_depth,
                                );
                                let mut pyro = None;
                                let codec = match codec_id {
                                    CODEC_KEEP => None,
                                    CODEC_H264 => Some(StreamCodec::Hw(HwCodec::H264)),
                                    CODEC_H265 => Some(StreamCodec::Hw(HwCodec::H265)),
                                    CODEC_AV1 => Some(StreamCodec::Hw(HwCodec::AV1)),
                                    CODEC_PYROWAVE => match pyro_request(&settings, pyro_available)
                                    {
                                        Ok(p) => {
                                            pyro = Some(p);
                                            Some(StreamCodec::PyroWave)
                                        }
                                        Err(why) => {
                                            // Once per request, which is rare:
                                            // a person asked for this.
                                            log::warn!("refusing PyroWave: {why}");
                                            continue;
                                        }
                                    },
                                    _ => {
                                        log::warn!(
                                            "unknown codec id {codec_id} in encode settings"
                                        );
                                        continue;
                                    }
                                };
                                // `RC_KEEP` is not a mode, it is the
                                // absence of one: a depth-only message must
                                // not take the bitrate away from whoever is
                                // managing it. Read as a mode it would have
                                // meant CQP at quality zero.
                                let rate_control = match rc {
                                    nesprotocol::RC_KEEP => None,
                                    nesprotocol::RC_CBR => Some(RateControlMode::Cbr),
                                    nesprotocol::RC_CQP => Some(RateControlMode::Cqp),
                                    other => {
                                        log::warn!(
                                            "unknown rate control mode {other} in encode settings; keeping current"
                                        );
                                        None
                                    }
                                };
                                let bit_depth = depth.and_then(|d| match d {
                                    0 => Some(EncodeBitDepth::Eight),
                                    1 => Some(EncodeBitDepth::Ten),
                                    _ => None,
                                });
                                let change = EncodeSettingsChange {
                                    codec,
                                    rate_control_mode: rate_control,
                                    value,
                                    bit_depth,
                                    pyro,
                                };
                                if reconfig_tx.send(change).is_err() {
                                    log::warn!("reconfig channel closed, stopping cmd listener");
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            log::warn!("cmd listener error: {e}");
                            break;
                        }
                        _ => {}
                    }
                }
            })
            .map_err(|e| format!("spawn idr: {e}"))?;

        log::info!(
            "pipeline ready — {:?} {}x{} @ {}FPS, {} -> {}",
            codec,
            config.width,
            config.height,
            config.fps,
            config.rate_control,
            ipc_path.display(),
        );
        Ok(Self {
            frame_tx,
            encoder_thread,
            capture_progress: capture_progress.clone(),
            present_progress,
            stall_probe,
            progress_epoch,
            idr_requested,
            shutdown,
            capture_fps,
            encode_avg_ms,
            capture_ms,
            dropped_frames,
            present_attempts,
            capture_attempts,
            timing,
        })
    }

    /// Say where the game's present thread has got to.
    pub fn note_present(&self, step: PresentStep) {
        self.present_progress.note(self.progress_epoch, step as u32);
    }

    /// What to describe the device with when a stall is noticed.
    pub fn set_stall_probe(&self, probe: Box<dyn Fn() -> String + Send>) {
        if let Ok(mut p) = self.stall_probe.lock() {
            *p = Some(probe);
        }
    }

    pub fn push_frame(&self, frame: CapturedFrame) -> bool {
        // Counted on success only. It used to be incremented before the send,
        // so a frame the channel refused was reported both as captured and as
        // dropped, and the capture rate read as the rate the ring offered
        // rather than the rate the encoder accepted — which is the number
        // anyone reading it wants.
        // The game's own thread, reached from the present hook. It is the
        // start of the chain and the only part nothing else can speak for: if
        // the game stops presenting, or the layer stops capturing what it
        // presents, every thread downstream sits idle waiting and none of them
        // is stuck. An idle thread looks healthy, which is how a stopped
        // capture reads as a working encoder.
        self.capture_progress.note(self.progress_epoch, 7);
        match self.frame_tx.try_send(frame) {
            Ok(()) => {
                self.capture_fps.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(_) => {
                self.dropped_frames.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }

    /// Stop the pipeline and wait up to `timeout` for the encoder thread to
    /// have dropped everything it built. Whether it did.
    ///
    /// The thread notices within one receive timeout of the flag, or at once
    /// when the frame channel closes, which dropping the handle does.
    pub fn finish(mut self, timeout: std::time::Duration) -> bool {
        self.shutdown();
        let Some(thread) = self.encoder_thread.take() else {
            return true;
        };
        drop(self);
        let deadline = Instant::now() + timeout;
        while !thread.is_finished() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let _ = thread.join();
        true
    }

    pub fn request_idr(&self) {
        self.idr_requested.store(true, Ordering::Relaxed);
    }
}
impl Drop for PipelineHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
//  Encoder thread
// ─────────────────────────────────────────────────────────────────────────────

struct EncoderConfig {
    width: u32,
    height: u32,
    fps: u32,
    rate_control: RateControl,
    idr_interval: u32,
    encoder_tuning_mode: EncoderTuningMode,
    pixel_format: PixelFormat,
    /// `None` until there is something to encode: a GPU with no hardware
    /// encoder waits here for a client to ask for PyroWave.
    codec: Option<StreamCodec>,
    ctx: Option<pixelforge::VideoContext>,
    pyro_ctx: Option<nespyro::Context>,
    /// What the last PyroWave request named.
    pyro: Option<PyroSettings>,
    idr_requested: Arc<AtomicBool>,
    reconfig_rx: mpsc::Receiver<EncodeSettingsChange>,
    current_codec: Arc<AtomicU8>,
    wanted_depth_override: Option<EncodeBitDepth>,
    /// What the compositor says the surface's colour is, when the swapchain
    /// does not. See [`effective_colorspace`].
    declared_colorspace: Arc<AtomicU32>,
    /// What that resolved to for the frames being encoded, for the clients.
    stream_colorspace: Arc<AtomicU32>,
    needs_reconfig_flag: Arc<AtomicBool>,
    /// Present-to-encoder latency in milliseconds, as `f32` bits. Written here
    /// now that this thread is the one doing the waiting.
    capture_ms: Arc<AtomicU32>,
}

#[derive(Debug, Clone)]
pub struct EncodeSettingsChange {
    pub codec: Option<StreamCodec>,
    /// `None` leaves rate control exactly as it is, which is what a message
    /// that only means to change something else says.
    pub rate_control_mode: Option<RateControlMode>,
    pub value: u32,
    pub bit_depth: Option<EncodeBitDepth>,
    /// Set exactly when `codec` is PyroWave.
    pub pyro: Option<PyroSettings>,
}

fn encoder_thread(
    mut cfg: EncoderConfig,
    frame_rx: mpsc::Receiver<CapturedFrame>,
    encoded_tx: mpsc::SyncSender<EncodedFrame>,
    shutdown: Arc<AtomicBool>,
    epoch: Instant,
    progress: Arc<Progress>,
) {
    let ctx = cfg.ctx.take();
    let pyro_ctx = cfg.pyro_ctx.take();

    // At most one of these exists at a time: a codec switch drops whichever
    // was running before the other is built.
    let mut encoder_state: Option<PerFrameEncoder> = None;
    let mut pyro_state: Option<PyroEncoder> = None;
    // Last VkFormat we refused, so the error is logged on change rather than
    // once per frame.
    let mut unsupported_format: Option<u32> = None;
    // So "nothing to encode yet" is said once rather than per frame.
    let mut said_idle = false;

    let mut frame_number = 0u32;

    // Slots whose image an encoder may still be reading, oldest first, until
    // that is known to be done. See `HeldSlot`. The hardware path holds one
    // at a time; PyroWave up to its two frames in flight.
    let mut held: std::collections::VecDeque<HeldSlot> = std::collections::VecDeque::new();

    let wanted_depth = std::env::var("NESCAPTURE_DEPTH");
    // So the ten-bit refusal is said once per codec rather than per frame.
    let mut warned_depth = false;
    // When the last encoder build failed, and what it said, so a configuration
    // the device refuses is not rebuilt on every frame.
    let mut init_failed_at: Option<std::time::Instant> = None;
    let mut last_init_error: Option<String> = None;

    loop {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }

        // Also on idle ticks, so the last frame before a pause gives its slot
        // back: a ring rebuild waits for every slot.
        release_done(&mut held);

        // Check for dynamic encode settings changes
        if let Ok(change) = cfg.reconfig_rx.try_recv() {
            // A bitrate is the one setting that can move without rebuilding
            // anything, and it is the one that moves most often -- a congestion
            // controller adjusts it continuously, and every rebuild costs an IDR.
            // An IDR is the largest frame there is, so paying one per adjustment
            // would spend the most on the path least able to afford it, at the
            // exact moment it is struggling. Everything else here -- a codec, a
            // bit depth, a rate-control *mode* -- changes the video session
            // itself and cannot avoid the rebuild.
            // A change that asks for what is already happening still costs
            // a rebuild and an IDR, and the negotiation sends one every time a
            // client connects -- including the common case where the client
            // wants exactly what this encoder is already producing.
            if changes_nothing(&change, cfg.codec, cfg.wanted_depth_override, cfg.pyro) {
                log::debug!("reconfig asks for the current settings; nothing to do");
                continue;
            }
            if cfg.codec == Some(StreamCodec::PyroWave)
                && let Some(kbps) = pyro_bitrate_only(&change, cfg.pyro, cfg.wanted_depth_override)
                && let (Some(state), Some(settings)) = (pyro_state.as_mut(), cfg.pyro.as_mut())
            {
                state
                    .encoder
                    .set_target_bitrate(u64::from(kbps).saturating_mul(1_000));
                settings.kbps = kbps;
                log::trace!("PyroWave rate → {kbps} kbps (no rebuild)");
                continue;
            }
            if matches!(cfg.codec, Some(StreamCodec::Hw(_)))
                && let Some(kbps) = bitrate_only_change(
                    &change,
                    cfg.rate_control,
                    cfg.codec,
                    cfg.wanted_depth_override,
                )
                && let Some(state) = encoder_state.as_mut()
            {
                match state.encoder.set_target_bitrate(bps(kbps)) {
                    Ok(()) => {
                        cfg.rate_control = cfg.rate_control.retargeted(kbps);
                        // Same reasoning as the hub's own line: a controller
                        // tracking a moving path retunes every second.
                        log::trace!("bitrate → {kbps} kbps (no rebuild, no IDR)");
                        continue;
                    }
                    // Refused means this encode has no bitrate to retarget, so
                    // fall through and rebuild it as one that does.
                    Err(e) => log::info!("live retune refused ({e}), rebuilding"),
                }
            }
            // A codec this device has no encoder for is refused here, before
            // anything else in the change is applied: half a change would
            // leave the running encode configured for a codec it is not.
            let unavailable = match change.codec {
                Some(StreamCodec::PyroWave) => pyro_ctx.is_none(),
                Some(StreamCodec::Hw(_)) => ctx.is_none(),
                None => false,
            };
            if unavailable {
                log::warn!(
                    "reconfig to {:?} refused: this device has no encoder for it",
                    change.codec
                );
                continue;
            }
            log::info!(
                "reconfig: codec={:?}, rc={:?}, value={}",
                change.codec,
                change.rate_control_mode,
                change.value,
            );
            // A PyroWave request's rate is PyroWave's alone. Folding it into
            // the hardware rate control would leave the next hardware encode
            // aiming at hundreds of megabits.
            if change.codec == Some(StreamCodec::PyroWave) {
                cfg.pyro = change.pyro;
            } else {
                match change.rate_control_mode {
                    // Said nothing about rate control, so nothing changes. The
                    // rebuild below still happens: a depth change needs one.
                    None => {}
                    // `retargeted` rather than an outright CBR, so a VBR encode
                    // keeps its ceiling across a rebuild it is having for some
                    // other reason -- a codec change, say. The settings message
                    // has no way to name VBR, so every bitrate arrives labelled
                    // CBR; reading that label as a mode would mean a ceiling
                    // asked for at launch survived only until the first codec
                    // switch.
                    Some(RateControlMode::Cbr) => {
                        cfg.rate_control = cfg.rate_control.retargeted(change.value);
                    }
                    Some(RateControlMode::Cqp) => {
                        cfg.rate_control = RateControl::Cqp { qp: change.value };
                    }
                    _ => {
                        log::warn!(
                            "unsupported rate control mode {:?}, keeping current",
                            change.rate_control_mode
                        );
                    }
                }
            }
            if let Some(codec) = change.codec {
                cfg.codec = Some(codec);
            }
            if let Some(depth) = change.bit_depth {
                cfg.wanted_depth_override = Some(depth);
            }
            // Drop old encoder state to force re-creation with new settings
            drop_encoder(&mut encoder_state, &mut pyro_state, &mut held);
            init_failed_at = None;
            // Signal IPC thread to set FLAG_RECONFIG on next frame
            cfg.needs_reconfig_flag.store(true, Ordering::Relaxed);
            // Update IPC thread with new codec
            cfg.current_codec
                .store(protocol_codec(cfg.codec), Ordering::Relaxed);
            // Request IDR so first frame after reconfig has new SPS/PPS
            cfg.idr_requested.store(true, Ordering::Relaxed);
        }

        progress.note(epoch, 1);
        let mut raw = match frame_rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(frame) => frame,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        let Some(codec) = cfg.codec else {
            // Dropping the frame gives its slot straight back.
            if !said_idle {
                log::info!("no encoder chosen yet; frames are dropped until a client asks for one");
                said_idle = true;
            }
            continue;
        };
        said_idle = false;

        // Wait for the blit and export the buffer. This used to be a thread of
        // its own between the present hook and here; it is cheaper on this one,
        // because the blit it waits for was submitted a frame earlier and has
        // already completed, and every frame saves a channel and a wakeup.
        let Some(ds) = crate::state::DEVICE_STATE
            .get(&raw.ds_key)
            .map(|s| s.clone())
        else {
            log::error!("encoder: device state gone");
            break;
        };
        let Some(mut source) = crate::present::resolve_source(&ds, &raw) else {
            continue;
        };

        // Measured from the game's present, not from the top of this iteration:
        // the wait above is part of what capture costs.
        let capture_elapsed = raw.present_time.elapsed().as_secs_f32() * 1000.0;
        cfg.capture_ms
            .store(capture_elapsed.to_bits(), Ordering::Relaxed);

        let Some(input_fmt) = vk_format_to_input_format(raw.vk_format) else {
            // Drop the frame rather than encode it wrongly. Logged once per
            // format so a persistent mismatch says so without filling the log
            // sixty times a second.
            if unsupported_format.replace(raw.vk_format) != Some(raw.vk_format) {
                log::error!(
                    "VkFormat {} has no colour-conversion input format — dropping frames. \
                     The stream will stall rather than carry wrong colour.",
                    raw.vk_format
                );
            }
            continue;
        };

        let requested_depth = if let Some(ov) = cfg.wanted_depth_override {
            ov
        } else {
            match wanted_depth.as_deref() {
                Ok("10") => EncodeBitDepth::Ten,
                // Eight rather than the source's own depth. What the game chose
                // to render into says what *it* wanted, not what this stream
                // should carry or what the encoder can produce -- and deriving
                // one from the other means a game opening a 10-bit swapchain
                // silently selects an encode profile the hardware may not have.
                // Control does exactly that, and picked a profile that does not
                // exist.
                _ => EncodeBitDepth::Eight,
            }
        };

        // Resolved per frame, because the compositor can say what a surface
        // is after the swapchain that carries it was created -- and on the
        // path that needs this, it always does.
        let declared = match cfg.declared_colorspace.load(Ordering::Relaxed) {
            u32::MAX => None,
            value => Some(value),
        };
        let frame_colorspace = effective_colorspace(raw.vk_colorspace, declared);
        cfg.stream_colorspace
            .store(frame_colorspace, Ordering::Relaxed);

        // Which ring slot the frame is in, for the slot hold below.
        let buffer_index = raw.slot.as_ref().map(|s| s.index()).unwrap_or(0);

        let future = match codec {
            StreamCodec::PyroWave => {
                let (Some(pyro_ctx), Some(settings)) = (pyro_ctx.as_ref(), cfg.pyro) else {
                    // Refused before it got here; unreachable unless that
                    // check is lost.
                    log::error!("PyroWave chosen with no nespyro context or no settings");
                    cfg.codec = None;
                    continue;
                };
                let FrameSource::Shared { image, blit } = source else {
                    log::error!("PyroWave chosen on a device of the encoder's own");
                    cfg.codec = None;
                    continue;
                };
                let key = PyroKey {
                    width: raw.width,
                    height: raw.height,
                    input_fmt,
                    colorspace: frame_colorspace,
                    ten_bit: requested_depth == EncodeBitDepth::Ten,
                    chroma: settings.chroma,
                    packet_size: settings.packet_size,
                };
                if pyro_state.as_ref().is_none_or(|s| s.key != key) {
                    if let Some(failed_at) = init_failed_at
                        && failed_at.elapsed() < INIT_RETRY_INTERVAL
                    {
                        frame_number += 1;
                        continue;
                    }
                    drop_encoder(&mut encoder_state, &mut pyro_state, &mut held);
                    let layer = *ds.layer_surface.lock().unwrap();
                    match PyroEncoder::new(pyro_ctx, key, settings.kbps, cfg.fps, layer) {
                        Ok(s) => {
                            init_failed_at = None;
                            last_init_error = None;
                            pyro_state = Some(s);
                        }
                        Err(e) => {
                            if last_init_error.as_deref() != Some(e.as_str()) {
                                log::error!("PyroWave encoder (re)init: {e}");
                                last_init_error = Some(e);
                            }
                            init_failed_at = Some(std::time::Instant::now());
                            frame_number += 1;
                            continue;
                        }
                    }
                }
                let state = pyro_state.as_mut().expect("built above");
                // Every PyroWave frame is a key frame, so a request for one
                // has already been met.
                cfg.idr_requested.store(false, Ordering::Relaxed);

                progress.note(epoch, 2);
                let wait = nespyro::TimelinePoint::new(blit.semaphore, blit.value);
                match state.encoder.encode_after(
                    image,
                    input_fmt.vk_format(),
                    ash::vk::ImageLayout::GENERAL,
                    &[wait],
                ) {
                    Ok(future) => {
                        // The slot stays the encoder's until its timeline says
                        // the frame is done with: nespyro reads the image in
                        // place, as late as its own queue gets to it.
                        let done = state.encoder.last_submission();
                        if let Some(guard) = raw.slot.take() {
                            held.push_back(HeldSlot {
                                guard,
                                slot: buffer_index,
                                converted: pixelforge::TimelinePoint::new(
                                    done.semaphore,
                                    done.value,
                                ),
                                ds: ds.clone(),
                            });
                        }
                        Pending::Pyro(future)
                    }
                    Err(e) => {
                        log::warn!("PyroWave encode frame {frame_number}: {e}");
                        frame_number += 1;
                        continue;
                    }
                }
            }
            StreamCodec::Hw(hw) => {
                let Some(ctx) = ctx.as_ref() else {
                    log::error!("{hw:?} chosen with no Vulkan Video context");
                    cfg.codec = None;
                    continue;
                };
                let bit_depth = depth_for_codec(hw, requested_depth, &mut warned_depth);
                let out_fmt = output_format(cfg.pixel_format, bit_depth);

                // The geometry joins the guard. It used to be absent, and
                // `cfg.width` / `cfg.height` were whatever the *first* frame
                // happened to be, so a game that changed resolution kept being
                // encoded at the old one: shrinking left a band of the previous
                // picture down the right edge and along the bottom, and growing
                // had no surface large enough to hold the frame.
                let state = match encoder_state.as_mut() {
                    Some(s)
                        if encoder_still_serves(
                            (
                                s.width,
                                s.height,
                                s.bit_depth,
                                s.pixel_format,
                                s.colorspace,
                                s.input_fmt,
                            ),
                            (
                                raw.width,
                                raw.height,
                                bit_depth,
                                cfg.pixel_format,
                                frame_colorspace,
                                input_fmt,
                            ),
                        ) =>
                    {
                        s
                    }
                    _ => {
                        // Building an encoder is expensive and a configuration
                        // the device cannot do will not start working on the
                        // next frame. Without this, a refused profile is
                        // retried sixty times a second forever -- which is how
                        // an unsupported ten-bit H.264 request turned into a
                        // log with nothing else in it and a session that never
                        // recovered.
                        if let Some(failed_at) = init_failed_at
                            && failed_at.elapsed() < INIT_RETRY_INTERVAL
                        {
                            frame_number += 1;
                            continue;
                        }
                        if let Some(old) = encoder_state.as_ref() {
                            if old.width != raw.width || old.height != raw.height {
                                log::info!(
                                    "resolution changed {}x{} -> {}x{}, rebuilding the encoder",
                                    old.width,
                                    old.height,
                                    raw.width,
                                    raw.height,
                                );
                            }
                            // Said out loud because a game can change this
                            // without changing anything else about the surface
                            // -- Cyberpunk's HDR10 and scRGB modes differ in
                            // the format and in nothing the old check looked at.
                            if old.input_fmt != input_fmt {
                                log::info!(
                                    "surface format changed {:?} -> {:?}, rebuilding the encoder",
                                    old.input_fmt,
                                    input_fmt,
                                );
                            }
                        }
                        // The old converter may still be reading a held slot,
                        // and the held slot's point is on the old converter's
                        // timeline.
                        drop_encoder(&mut encoder_state, &mut pyro_state, &mut held);
                        // The surface's name as the swapchain tracked it. The
                        // format announced below is this encoder's, not a
                        // profile's; a device that is not the one carrying the
                        // swapchain has no key and announces nothing.
                        let layer = *ds.layer_surface.lock().unwrap();
                        match PerFrameEncoder::new(
                            ctx,
                            hw.to_pixelforge(),
                            raw.width,
                            raw.height,
                            cfg.fps,
                            cfg.rate_control,
                            cfg.idr_interval,
                            cfg.encoder_tuning_mode,
                            cfg.pixel_format,
                            bit_depth,
                            input_fmt,
                            out_fmt,
                            frame_colorspace,
                            matches!(source, FrameSource::Shared { .. }),
                            layer,
                        ) {
                            Ok(s) => {
                                init_failed_at = None;
                                last_init_error = None;
                                encoder_state = Some(s);
                                encoder_state.as_mut().unwrap()
                            }
                            Err(e) => {
                                // Said once per distinct failure. The same
                                // refusal every second says nothing the first
                                // one did not, and buries the one that is
                                // different.
                                if last_init_error.as_deref() != Some(e.as_str()) {
                                    log::error!("encoder (re)init: {e}");
                                    last_init_error = Some(e);
                                }
                                init_failed_at = Some(std::time::Instant::now());
                                frame_number += 1;
                                continue;
                            }
                        }
                    }
                };

                // Only when something asked. Periodic key frames are the
                // encoder's own schedule, set by `with_gop_size` -- counting
                // frames here as well meant two mechanisms driving one thing,
                // and the encoder's schedule being the one that could be turned
                // off. Turning it off changed nothing, because this kept asking
                // every four seconds regardless.
                if cfg.idr_requested.swap(false, Ordering::Relaxed) {
                    state.encoder.request_idr();
                }

                progress.note(epoch, 2);
                let result = match &mut source {
                    // The encoder converts RGB itself: it copies the slot and
                    // waits for the copy before returning, so the slot needs no
                    // holding.
                    FrameSource::Shared { image, blit } if state.converter.is_none() => state
                        .encoder
                        .encode_after(*image, &[*blit])
                        .map_err(|e| anyhow::anyhow!("Encoder::encode_after: {e}")),
                    FrameSource::Shared { image, blit } => {
                        let converter = state.converter.as_mut().expect("guarded above");
                        let (result, converted) =
                            shared_encode_frame(converter, &mut state.encoder, *image, *blit);
                        // Replacing the held slot is what releases it: a
                        // successful conversion started only once the previous
                        // one had finished.
                        if let (Some(converted), Some(guard)) = (converted, raw.slot.take()) {
                            while let Some(prev) = held.pop_front() {
                                prev.release();
                            }
                            held.push_back(HeldSlot {
                                guard,
                                slot: buffer_index,
                                converted,
                                ds: ds.clone(),
                            });
                        }
                        result
                    }
                    FrameSource::Pixels(pixels) => cpu_encode_frame(
                        ctx,
                        hw.to_pixelforge(),
                        &mut state.encoder,
                        pixels.as_slice(),
                        raw.width,
                        raw.height,
                        raw.vk_format,
                    ),
                };
                match result {
                    Ok(future) => Pending::Hw(future),
                    Err(e) => {
                        log::warn!("encode frame {frame_number}: {e}");
                        frame_number += 1;
                        continue;
                    }
                }
            }
        };

        // Blocking, deliberately. Dropping an encoded frame does not just
        // waste the encode — it breaks the reference chain. The encoder's DPB
        // believes the frame exists and codes later frames against it, so a
        // decoder that never receives it shows corruption until the next IDR.
        // Blocking here pushes back through `frame_rx` to `push_frame`, where a
        // drop is free: that frame never entered the encoder and no later
        // frame refers to it.
        let pending = EncodedFrame {
            future,
            present_time: raw.present_time,
            width: raw.width,
            height: raw.height,
        };
        // The blocking send. If the thread draining this stops, every frame
        // after the second one waits here forever.
        progress.note(epoch, 3);
        if encoded_tx.send(pending).is_err() {
            break;
        }

        frame_number += 1;
    }

    // Flush
    if let Some(state) = encoder_state.as_mut() {
        let _ = state.encoder.flush();
    }
    drop_encoder(&mut encoder_state, &mut pyro_state, &mut held);

    log::info!("encoder thread exited");
}

/// The configuration a PyroWave encoder was built for. A frame wanting any
/// other needs a new encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PyroKey {
    width: u32,
    height: u32,
    input_fmt: InputFormat,
    colorspace: u32,
    /// Whether ten bits were asked for. An HDR stream gets sixteen-bit planes
    /// either way.
    ten_bit: bool,
    chroma: u8,
    packet_size: u16,
}

struct PyroEncoder {
    encoder: nespyro::Encoder,
    key: PyroKey,
}

impl PyroEncoder {
    fn new(
        ctx: &nespyro::Context,
        key: PyroKey,
        kbps: u32,
        fps: u32,
        layer: Option<LayerSurfaceKey>,
    ) -> Result<Self, String> {
        let config = pyro_config(key, kbps, fps)?;
        log::info!(
            "(re)init PyroWave encoder: {}x{} {:?} {:?} {:?} → {:?}, {kbps} kbps, packets of {} bytes",
            key.width,
            key.height,
            config.chroma,
            config.depth,
            config.source,
            if config.colour.is_hdr() {
                "BT.2020 PQ"
            } else {
                "BT.709"
            },
            key.packet_size,
        );
        let encoder = nespyro::Encoder::new(ctx.clone(), config)
            .map_err(|e| format!("nespyro::Encoder::new: {e}"))?;
        // The encoder exists and produces frames from this key; the registry
        // hears about it now, so a catalog that advertises the surface is
        // describing the stream that actually runs.
        announce_pyro_format(layer, &key, fps);
        Ok(Self { encoder, key })
    }
}

/// nespyro's configuration for a key, decided by the same `source_spec` and
/// `stream_spec` the hardware path's converter uses, so the two codecs cannot
/// disagree about what a surface is.
fn pyro_config(key: PyroKey, kbps: u32, fps: u32) -> Result<nespyro::EncodeConfig, String> {
    let source = source_spec(key.colorspace, key.input_fmt);
    let stream = stream_spec(source);
    let (colour, depth) = match stream {
        ColorSpec::Bt2020Pq => (
            nespyro::ColourDescription::bt2020_pq(),
            nespyro::Depth::Sixteen,
        ),
        ColorSpec::Srgb => (
            nespyro::ColourDescription::bt709(),
            if key.ten_bit {
                nespyro::Depth::Sixteen
            } else {
                nespyro::Depth::Eight
            },
        ),
        other => return Err(format!("{other:?} is not a stream PyroWave can carry")),
    };
    let source = match source {
        ColorSpec::Srgb => nespyro::Source::Srgb,
        ColorSpec::Bt709Linear => nespyro::Source::Bt709Linear,
        ColorSpec::Bt2020Linear => nespyro::Source::Bt2020Linear,
        ColorSpec::Bt2020Pq => nespyro::Source::Bt2020Pq,
    };
    let chroma = match key.chroma {
        nesprotocol::pyrowave::CHROMA_444 => nespyro::Chroma::Yuv444,
        _ => nespyro::Chroma::Yuv420,
    };
    // pixelforge's own figure for the same source, so a surface is exactly as
    // bright whichever encoder carries it: 80 nits for scRGB, 203 for the rest.
    let white = source_spec(key.colorspace, key.input_fmt).reference_white_nits();
    let config = nespyro::EncodeConfig::new(key.width, key.height);
    let config = match white {
        Some(nits) => config.with_reference_white(nits),
        None => config,
    };
    Ok(config
        .with_chroma(chroma)
        .with_depth(depth)
        .with_colour(colour, source)
        .with_frame_rate(fps.max(1), 1)
        .with_target_bitrate(u64::from(kbps).saturating_mul(1_000))
        .with_packet_size(usize::from(key.packet_size)))
}

/// The new PyroWave rate when a change is nothing but one.
fn pyro_bitrate_only(
    change: &EncodeSettingsChange,
    current: Option<PyroSettings>,
    current_depth: Option<EncodeBitDepth>,
) -> Option<u32> {
    let current = current?;
    if change.rate_control_mode != Some(RateControlMode::Cbr) || change.value == 0 {
        return None;
    }
    if change.codec.is_some_and(|c| c != StreamCodec::PyroWave) {
        return None;
    }
    if change.bit_depth.is_some_and(|d| Some(d) != current_depth) {
        return None;
    }
    if change
        .pyro
        .is_some_and(|p| p.chroma != current.chroma || p.packet_size != current.packet_size)
    {
        return None;
    }
    Some(change.value)
}

/// Give back every held slot whose encoder is done with it, oldest first.
///
/// In order, and stopping at the first that is not done: points on one
/// timeline are reached in order, so a later one being reached says nothing
/// that the earlier one has not.
fn release_done<H: Hold>(held: &mut std::collections::VecDeque<H>) {
    while held.front().is_some_and(H::done) {
        held.pop_front().expect("checked").release();
    }
}

/// Something held until a GPU point is reached: a [`HeldSlot`], or a stand-in
/// in tests, where there is no device to hold a slot of.
trait Hold {
    fn done(&self) -> bool;
    fn release(self);
}

impl Hold for HeldSlot {
    fn done(&self) -> bool {
        HeldSlot::done(self)
    }
    fn release(self) {
        HeldSlot::release(self)
    }
}

/// The chroma id for a pixel format, or `None` when there is none this build
/// names.
///
/// Four-two-two has no PyroWave chroma id, and inventing one would describe a
/// picture the compositor cannot match to a decode format. The layer loses its
/// announcement, not the encoder: the surface still exists and still presents.
fn chroma_id(pixel_format: PixelFormat) -> Option<u8> {
    match pixel_format {
        PixelFormat::Yuv420 => Some(nesprotocol::pyrowave::CHROMA_420),
        PixelFormat::Yuv444 => Some(nesprotocol::pyrowave::CHROMA_444),
        PixelFormat::Yuv422 => None,
    }
}

/// The picture this encoder actually produces, as the registry's record.
///
/// Every field is the encoder's own construction argument: the codec it was
/// built for, the extent its session is pinned to, the frame rate it was
/// configured with, the component depth it writes and the chroma its pixel
/// format names. `Err` names the field this build cannot state — a frame rate
/// that does not fit the wire, a codec with no v4 id, a chroma with no id —
/// because the alternative is announcing a picture nobody produced.
fn announced_format(
    codec: Codec,
    width: u32,
    height: u32,
    fps: u32,
    bit_depth: EncodeBitDepth,
    pixel_format: PixelFormat,
) -> Result<LayerFormat, &'static str> {
    let codec_id = codec_id_from_ipc(match codec {
        Codec::H264 => CODEC_H264,
        Codec::H265 => CODEC_H265,
        Codec::AV1 => CODEC_AV1,
    })
    .ok_or("the codec has no v4 id")?;
    Ok(LayerFormat {
        codec_id,
        width,
        height,
        fps: u16::try_from(fps).map_err(|_| "the frame rate does not fit the wire's u16")?,
        bit_depth: match bit_depth {
            EncodeBitDepth::Eight => 8,
            EncodeBitDepth::Ten => 10,
        },
        chroma: chroma_id(pixel_format).ok_or("the pixel format has no chroma id")?,
    })
}

/// Tell the compositor what the encoder that just started produces.
///
/// Best effort, like `Added`: a registry that is absent or has gone away costs
/// the catalog this surface's picture, not the encoder or the surface. Called
/// from the encoder's own constructor, so a re-init with another codec, size,
/// rate or depth announces the new picture and a failed init announces nothing.
fn announce_layer_format(
    layer: Option<LayerSurfaceKey>,
    codec: Codec,
    width: u32,
    height: u32,
    fps: u32,
    bit_depth: EncodeBitDepth,
    pixel_format: PixelFormat,
) {
    let Some(key) = layer else {
        return;
    };
    match announced_format(codec, width, height, fps, bit_depth, pixel_format) {
        Ok(format) => crate::layer_ipc::announce(&LayerMessage::Format(key, format)),
        Err(reason) => log::info!(
            "layer ipc — {codec:?} {width}x{height}@{fps} {bit_depth:?} {pixel_format:?} cannot be \
             announced: {reason}; the surface has no layer picture in the catalog"
        ),
    }
}

/// The picture a PyroWave encoder produces, as the registry's record.
///
/// `Err` names the one field the wire cannot carry (a frame rate past `u16`);
/// every other value is the `PyroKey` the encoder was built with, so nothing is
/// guessed from a profile.
fn pyro_layer_format(key: &PyroKey, fps: u32) -> Result<LayerFormat, &'static str> {
    Ok(LayerFormat {
        codec_id: nesprotocol::v4::codec::CODEC_ID_PYROWAVE,
        width: key.width,
        height: key.height,
        fps: u16::try_from(fps).map_err(|_| "the frame rate does not fit the wire's u16")?,
        bit_depth: if key.ten_bit { 10 } else { 8 },
        chroma: key.chroma,
    })
}

/// Announce what the PyroWave encoder that just started produces.
///
/// PyroWave is the one codec whose frames do not come from
/// [`PerFrameEncoder`]. Its settings are the `PyroKey` the encoder was built
/// with — the full extent, the requested component depth and the chroma the
/// packet format carries — so this states the same values the encoder was
/// configured for, not a profile's. The host still refuses a PyroWave
/// subscription; the announcement is what lets the catalog describe the
/// surface honestly instead of silently having no layer source.
fn announce_pyro_format(layer: Option<LayerSurfaceKey>, key: &PyroKey, fps: u32) {
    let Some(key_surface) = layer else {
        return;
    };
    match pyro_layer_format(key, fps) {
        Ok(format) => crate::layer_ipc::announce(&LayerMessage::Format(key_surface, format)),
        Err(reason) => log::info!(
            "layer ipc — PyroWave {}x{}@{fps} cannot be announced: {reason}; the surface has no \
             layer picture in the catalog",
            key.width,
            key.height
        ),
    }
}

struct PerFrameEncoder {
    encoder: Encoder,
    /// The colour space this encoder and its converter were built for.
    ///
    /// Part of what decides whether it still serves: the stream declares this
    /// in its own metadata and the converter is built around it, so a surface
    /// that changes colour needs a new one rather than a relabelled old one.
    colorspace: u32,
    /// The swapchain format this encoder and its converter were built to
    /// read.
    ///
    /// Part of what decides whether it still serves, and the part whose
    /// absence corrupted the picture: a converter reads its input at a fixed
    /// bytes-per-pixel, so one built for a packed 10-bit surface fed a float16
    /// one reads every row at half its length. That is not a colour error, it
    /// is the picture sheared into stripes.
    input_fmt: InputFormat,
    /// `None` when the encoder takes the RGB frame and converts it itself.
    converter: Option<ColorConverter>,
    bit_depth: EncodeBitDepth,
    pixel_format: PixelFormat,
    /// The geometry this encoder and its converter were built for.
    ///
    /// A Vulkan video session pins its coded extent at creation and the
    /// converter is sized to match, so a frame of a different size cannot be
    /// encoded by either -- it has to be rebuilt.
    width: u32,
    height: u32,
}

impl PerFrameEncoder {
    #[allow(clippy::too_many_arguments)]
    fn new(
        ctx: &pixelforge::VideoContext,
        codec: Codec,
        width: u32,
        height: u32,
        fps: u32,
        rate_control: RateControl,
        idr_interval: u32,
        encoder_tuning_mode: EncoderTuningMode,
        pixel_format: PixelFormat,
        bit_depth: EncodeBitDepth,
        input_fmt: InputFormat,
        out_fmt: OutputFormat,
        vk_colorspace: u32,
        in_place: bool,
        layer: Option<LayerSurfaceKey>,
    ) -> Result<Self, String> {
        let source = source_spec(vk_colorspace, input_fmt);
        log::info!(
            "(re)init encoder: {codec:?} {width}x{height} {pixel_format:?} {bit_depth:?} \
             {rate_control} {source:?} → {:?} {out_fmt:?}",
            stream_spec(source),
        );

        let mut enc_cfg = match codec {
            Codec::H264 => EncodeConfig::h264(width, height),
            Codec::H265 => EncodeConfig::h265(width, height),
            Codec::AV1 => EncodeConfig::av1(width, height),
        };
        enc_cfg = enc_cfg
            .with_frame_rate(fps, 1)
            .with_gop_size(idr_interval)
            .with_b_frames(0)
            .with_pixel_format(pixel_format)
            .with_bit_depth(bit_depth)
            .with_encode_usage_hint(EncodeUsageHint::Streaming)
            .with_encode_content_hint(EncodeContentHint::Rendered)
            .with_encoder_tuning_mode(encoder_tuning_mode);
        // Derived from the conversion rather than matched separately: the VUI
        // has to describe what the shader actually wrote, and two independent
        // matches on the same input drift the moment one gains an arm the other
        // does not. `color_description` answers from the same source, target and
        // range the converter is about to be built with.
        let conv_cfg = converter_config(width, height, input_fmt, out_fmt, vk_colorspace);
        enc_cfg =
            enc_cfg.with_color_description(conv_cfg.color_description().ok_or_else(|| {
                format!("colour space {vk_colorspace} has no encodable stream description")
            })?);
        // `Smooth` rather than `Recovering`, because this stream already has a
        // way to recover: the client asks for an IDR on the command socket
        // when it needs one. `Recovering` would restrict prediction on every
        // picture forever to buy a guarantee that is wanted seconds at a time,
        // and the restriction is expensive -- it is what turns the refreshed
        // band into a visible quality discontinuity.
        //
        // The cycle length is not set here on purpose. It follows the key
        // frame interval, bounded by the device and by how many refresh
        // regions the picture has, and that last bound is not visible from
        // this side: at 1080p an H.265 picture has 17 CTB rows, so a cycle
        // named in seconds was routinely asking for regions that do not exist.
        let refresh = intra_refresh_enabled().then_some(IntraRefresh::Smooth);
        let shape = intra_refresh_shape();
        if refresh.is_some() {
            log::info!(
                "intra refresh on, replacing periodic key frames{}",
                match shape {
                    Some(shape) => std::format!(" — shape {shape:?}"),
                    None => String::new(),
                }
            );
        }
        enc_cfg = enc_cfg
            .with_intra_refresh(refresh)
            .with_intra_refresh_mode(shape)
            .with_intra_refresh_qp_delta(intra_refresh_qp_delta());

        // The rate-control buffer is left unset: the encoder derives it from
        // the streaming usage hint above and the frame rate, which is the same
        // answer this used to compute and one fewer place to disagree.
        enc_cfg = match rate_control {
            RateControl::Cqp { qp } => enc_cfg
                .with_rate_control(RateControlMode::Cqp)
                .with_quality_level(qp),
            RateControl::Cbr { kbps } => enc_cfg
                .with_rate_control(RateControlMode::Cbr)
                .with_target_bitrate(bps(kbps)),
            RateControl::Vbr {
                target_kbps,
                max_kbps,
            } => enc_cfg
                .with_rate_control(RateControlMode::Vbr)
                .with_target_bitrate(bps(target_kbps))
                .with_max_bitrate(bps(max_kbps)),
        };

        if in_place
            && std::env::var("NESCAPTURE_RGB_ENCODE").as_deref() != Ok("0")
            && let Some(rgb) = conv_cfg.rgb_encode_input(ctx)
        {
            // Full range only. The hardware matrix is a whole shader pass
            // saved on every frame, but not at the cost of the samples: VCN 5
            // converts BT.709 to limited range whatever it is asked for, which
            // RADV now reports honestly instead of pretending otherwise, and
            // taking that offer would mean every session on that hardware
            // throws away range because of a firmware bug. The shader costs GPU
            // time; limited range costs picture, everywhere, until AMD fix it.
            //
            // Nothing here needs changing when they do - the driver will start
            // accepting full range and this will start succeeding.
            if let Some(description) = conv_cfg.color_description() {
                let rgb_cfg = enc_cfg
                    .clone()
                    .with_color_description(description)
                    .with_rgb_input(rgb);
                match Encoder::new(ctx.clone(), rgb_cfg) {
                    Ok(encoder) => {
                        log::info!(
                            "the encoder converts {rgb:?} to full-range YUV itself; no conversion shader"
                        );
                        announce_layer_format(
                            layer,
                            codec,
                            width,
                            height,
                            fps,
                            bit_depth,
                            pixel_format,
                        );
                        return Ok(Self {
                            encoder,
                            colorspace: vk_colorspace,
                            input_fmt,
                            converter: None,
                            bit_depth,
                            pixel_format,
                            width,
                            height,
                        });
                    }
                    Err(e) => log::info!(
                        "the encoder will not convert {rgb:?} at full range ({e}); using the shader"
                    ),
                }
            }
        }

        let encoder =
            Encoder::new(ctx.clone(), enc_cfg).map_err(|e| format!("Encoder::new: {e}"))?;

        let converter = Some(
            ColorConverter::new(ctx.clone(), conv_cfg)
                .map_err(|e| format!("ColorConverter::new: {e}"))?,
        );

        announce_layer_format(layer, codec, width, height, fps, bit_depth, pixel_format);

        Ok(Self {
            encoder,
            colorspace: vk_colorspace,
            input_fmt,
            converter,
            bit_depth,
            pixel_format,
            width,
            height,
        })
    }
}

/// The new target in kbps when a settings change is nothing but a bitrate.
///
/// `None` when anything else moved, in which case the session has to be rebuilt.
/// The comparisons against the running configuration matter: the debug overlay
/// sends every field on every apply, so a change that only moved the slider
/// still arrives carrying a codec and a bit depth. Treating those as changes
/// would rebuild the encoder -- and emit an IDR -- every time somebody nudged
/// the bitrate.
/// Pictures in one intra refresh cycle, or `None` for periodic key frames.
///
/// Intra refresh spreads a key frame's work across a cycle: each picture codes
/// one slice of the image as intra, so after a full cycle every part has been
/// refreshed and a decoder joining anywhere is correct within one cycle. The
/// same recovery, with no picture much larger than any other.
///
/// The cycle is expressed in *seconds* and converted, for the same reason the
/// rate-control buffer is expressed in frames: it is a recovery interval, and
/// how many pictures that is depends on the frame rate. It defaults to the IDR
/// interval it replaces, so the recovery guarantee does not quietly change
/// when this is turned on -- what changes is that the cost is paid evenly
/// rather than all at once.
///
/// Measured on RADV, H.264 1080p: the largest picture went from twice the
/// median to 1.2 times it, and the only one above the median was the opening
/// IDR. AV1 is not yet worth turning this on for; see the pixelforge test.
/// How much to shift QP inside the refresh band, or `None` for the encoder's
/// own default.
///
/// The band is freshly intra-coded every cycle and carries none of the
/// refinement its neighbours have built up, so it reads as a strip of lower
/// quality sweeping across the picture. A negative delta spends bits back into
/// it, out of the rest of the frame — which is a perceptual trade with no
/// closed form, so the number worth using is whichever looks best on the
/// content being streamed.
///
/// Ignored where the device cannot express it; the encoder says so and carries
/// on without one.
fn intra_refresh_qp_delta() -> Option<i32> {
    let raw = std::env::var("NESCAPTURE_INTRA_REFRESH_QP_DELTA").ok()?;
    match raw.trim().parse() {
        Ok(v) => Some(v),
        Err(_) => {
            log::warn!("NESCAPTURE_INTRA_REFRESH_QP_DELTA={raw:?} is not a number — ignored");
            None
        }
    }
}

/// Which shape the refresh regions take, from the environment.
///
/// `auto` (the default) lets the driver divide the picture and choose the
/// direction of the sweep, which is what the spec recommends when there is no
/// preference. `rows` sweeps a horizontal band down the picture and `columns`
/// a vertical band across it -- which of those looks better depends on how the
/// content moves, so it is a question for whoever is watching rather than one
/// answerable here. An unknown value is refused rather than guessed at.
fn intra_refresh_shape() -> Option<IntraRefreshShape> {
    let v = std::env::var("NESCAPTURE_INTRA_REFRESH_SHAPE").ok()?;
    match v.trim().to_ascii_lowercase().as_str() {
        "auto" | "" => None,
        "blocks" => Some(IntraRefreshShape::Blocks),
        "rows" | "row" => Some(IntraRefreshShape::Rows),
        "columns" | "column" | "cols" => Some(IntraRefreshShape::Columns),
        "partitions" | "partition" => Some(IntraRefreshShape::Partitions),
        other => {
            log::warn!("unknown intra refresh shape {other:?}; letting the driver choose");
            None
        }
    }
}

/// Whether to replace periodic key frames with an intra refresh cycle.
///
/// A plain switch. It used to name a cycle length in seconds, which turned out
/// to be a number this side cannot get right: the cycle is bounded by how many
/// refresh regions the picture has, and that depends on the codec's block size
/// and the device's capabilities. At 1080p an H.265 picture has 17 CTB rows
/// against H.264's 68 macroblock rows, so the same duration was valid for one
/// codec and impossible for the other. The encoder knows both and derives it.
fn intra_refresh_enabled() -> bool {
    match std::env::var("NESCAPTURE_INTRA_REFRESH").as_deref() {
        Ok("1" | "true" | "yes" | "on") => true,
        Ok("0" | "false" | "no" | "off") | Err(_) => false,
        Ok(other) => {
            log::warn!("NESCAPTURE_INTRA_REFRESH={other:?} is not a yes or a no — off");
            false
        }
    }
}

/// Whether `change` asks for exactly what the encoder is already doing.
///
/// Only true for a change that names no rate control: one that does is either
/// a retarget, which is handled without a rebuild anyway, or a mode change,
/// which is never a no-op.
fn changes_nothing(
    change: &EncodeSettingsChange,
    current_codec: Option<StreamCodec>,
    current_depth: Option<EncodeBitDepth>,
    current_pyro: Option<PyroSettings>,
) -> bool {
    if change.rate_control_mode.is_some() {
        return false;
    }
    if change.pyro.is_some() && change.pyro != current_pyro {
        return false;
    }
    let codec_same = change.codec.is_none_or(|c| Some(c) == current_codec);
    // `None` for the current depth means nothing has overridden the default,
    // which is eight bits -- so a request for eight bits is a no-op and a
    // request for ten is not.
    let depth_same = change.bit_depth.is_none_or(|d| {
        Some(d) == current_depth || (current_depth.is_none() && d == EncodeBitDepth::Eight)
    });
    codec_same && depth_same
}

fn bitrate_only_change(
    change: &EncodeSettingsChange,
    current: RateControl,
    current_codec: Option<StreamCodec>,
    current_depth_override: Option<EncodeBitDepth>,
) -> Option<u32> {
    if change.rate_control_mode != Some(RateControlMode::Cbr) {
        return None;
    }
    // Already under a bitrate. Coming *from* constant QP is a mode change, and
    // the session was built for the other one.
    //
    // A VBR encode qualifies, and that is the point. The settings message can
    // only say CBR or constant QP, so every bitrate a controller sends arrives
    // labelled CBR -- and reading the label rather than the number would tear
    // down a VBR session and rebuild it as CBR on the first adjustment, so a
    // ceiling asked for at launch would last exactly until the path moved.
    // What the message carries is a target; the mode is what was asked for.
    current.target_kbps()?;
    if change.codec.is_some_and(|c| Some(c) != current_codec) {
        return None;
    }
    if change
        .bit_depth
        .is_some_and(|d| Some(d) != current_depth_override)
    {
        return None;
    }
    Some(change.value)
}

/// Whether an existing encoder can take this frame, or has to be rebuilt.
///
/// **The geometry is part of the answer**, and it used to be missing. A Vulkan
/// video session pins its coded extent when it is created and the colour
/// converter is sized to match, so neither can take a frame of another size --
/// but the guard only compared bit depth and pixel format, and the dimensions
/// it built with came from whatever the *first* frame happened to be. A game
/// that changed resolution went on being encoded at the old one.
fn encoder_still_serves(
    existing: (u32, u32, EncodeBitDepth, PixelFormat, u32, InputFormat),
    wanted: (u32, u32, EncodeBitDepth, PixelFormat, u32, InputFormat),
) -> bool {
    existing == wanted
}

/// The bit depth a codec can actually encode, given what was asked for.
///
/// **H.264 has no ten-bit encode.** Main 10 exists on paper for H.264 only as a
/// vendor extension that no Vulkan Video implementation here offers, so asking
/// for it does not produce a worse stream, it produces
/// `ERROR_VIDEO_PROFILE_CODEC_NOT_SUPPORTED_KHR` and no stream at all. H.265 and
/// AV1 have it properly.
///
/// Clamped here rather than refused, because the caller asking is often not a
/// person: a client may send a depth alongside a codec change, and a session
/// that stops encoding is worse than one that encodes eight-bit.
/// How long to wait before rebuilding an encoder whose last build failed.
const INIT_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// How long a write to the IPC socket may wait before the frame is dropped.
///
/// Long enough to ride out a consumer that is briefly busy -- rebuilding a
/// decoder after a resolution change, say -- and short enough that it cannot
/// stop capture. There is no value here worth freezing the pipeline for: a
/// frame nobody could take in a quarter of a second is one nobody wanted.
const IPC_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

fn depth_for_codec(codec: HwCodec, requested: EncodeBitDepth, warned: &mut bool) -> EncodeBitDepth {
    if codec == HwCodec::H264 && requested == EncodeBitDepth::Ten {
        if !*warned {
            *warned = true;
            log::warn!("H.264 has no ten-bit encode; using eight-bit");
        }
        return EncodeBitDepth::Eight;
    }
    *warned = false;
    requested
}

/// A slot whose image the converter may still be reading.
///
/// On a shared device nothing waits for a conversion on the CPU, so a frame's
/// slot cannot go back to the ring the moment its conversion is submitted: the
/// next blit into it would race the read. It is held until the conversion is
/// known to be done instead, which costs nothing in steady state -- the next
/// frame's conversion waits for this one before it starts, so the slot is
/// released right after -- and a timeline poll on idle ticks otherwise.
///
/// The point is on the converter's own timeline, so it may only be looked at
/// while that converter exists. [`drop_encoder`] is what keeps it so.
struct HeldSlot {
    guard: crate::slots::SlotGuard,
    slot: usize,
    converted: pixelforge::TimelinePoint,
    ds: Arc<crate::state::DeviceState>,
}

impl HeldSlot {
    fn done(&self) -> bool {
        self.ds
            .shared_encoder()
            .is_none_or(|s| s.reached(self.converted))
    }

    /// Give the slot back. The blit it held finished before the conversion
    /// that waited on it did, so its timing can be read without waiting.
    fn release(self) {
        if let Some(ns) = unsafe { crate::capture::blit_gpu_time_ns(&self.ds, self.slot, false) }
            && let Ok(enc) = self.ds.encoder.lock()
            && let Some(ref h) = *enc
        {
            h.timing.blit.record(std::time::Duration::from_nanos(ns));
        }
        drop(self.guard);
    }
}

/// Drop whichever encoder there is, then the held slots.
///
/// In that order: dropping the converter waits for its last conversion, and
/// dropping a PyroWave encoder for its last frame, after which the held slots
/// are free and their points, on the dropped encoder's timeline, would be
/// dangling handles anyway.
fn drop_encoder(
    state: &mut Option<PerFrameEncoder>,
    pyro: &mut Option<PyroEncoder>,
    held: &mut std::collections::VecDeque<HeldSlot>,
) {
    *state = None;
    *pyro = None;
    while let Some(slot) = held.pop_front() {
        slot.release();
    }
}

/// Convert a slot image in place on the game's device and encode the result,
/// every step ordered on the GPU: the conversion waits for the blit, the
/// encode for the conversion.
///
/// Also returns the point the conversion signals, whenever it was submitted,
/// even if the encode then failed: the slot must be held until it is reached
/// either way.
fn shared_encode_frame(
    converter: &mut ColorConverter,
    encoder: &mut Encoder,
    image: ash::vk::Image,
    blit: pixelforge::TimelinePoint,
) -> (Result<EncodeFuture>, Option<pixelforge::TimelinePoint>) {
    let target = encoder.input_image();
    let converted =
        match converter.convert_async(image, ash::vk::ImageLayout::GENERAL, target, &[blit]) {
            Ok(p) => p,
            Err(e) => {
                return (
                    Err(anyhow::anyhow!("ColorConverter::convert_async: {e}")),
                    None,
                );
            }
        };
    let result = encoder
        .encode_after(target, &[converted])
        .map_err(|e| anyhow::anyhow!("Encoder::encode_after: {e}"));
    (result, Some(converted))
}

fn map_vk_format_raw(vk_format: u32) -> ash::vk::Format {
    ash::vk::Format::from_raw(vk_format as i32)
}

fn cpu_encode_frame(
    ctx: &pixelforge::VideoContext,
    codec: Codec,
    encoder: &mut Encoder,
    pixels: &[u8],
    width: u32,
    height: u32,
    vk_format: u32,
) -> Result<EncodeFuture> {
    use pixelforge::{EncodeBitDepth, InputImage};

    // This path reads four bytes per pixel and encodes eight-bit, so it can
    // only handle the eight-bit formats. A packed 10-bit buffer would be read
    // as eight-bit channels and an FP16 one is twice the size with float
    // samples; both produce a plausible-looking stream of nonsense. Refuse
    // instead -- an error here is recoverable, a corrupt stream is not
    // noticeable.
    if !matches!(
        vk_format_to_input_format(vk_format),
        Some(InputFormat::BGRA | InputFormat::RGBA | InputFormat::BGRx | InputFormat::RGBx)
    ) {
        anyhow::bail!(
            "CPU encode fallback cannot read VkFormat {vk_format}; it handles \
             eight-bit RGBA/BGRA only"
        );
    }

    let yuv = bgra_to_yuv420(pixels, width, height, vk_format);

    // The encoder's own codec. This was `H264` whatever the encoder was, which
    // sized and aligned the upload for the wrong codec's blocks.
    let mut input_image = InputImage::new(
        ctx.clone(),
        codec,
        width,
        height,
        EncodeBitDepth::Eight,
        PixelFormat::Yuv420,
    )
    .map_err(|e| anyhow::anyhow!("InputImage::new: {e}"))?;

    input_image
        .upload_yuv420_to(encoder.input_image(), &yuv)
        .map_err(|e| anyhow::anyhow!("upload_yuv420_to: {e}"))?;

    encoder
        .encode(encoder.input_image())
        .map_err(|e| anyhow::anyhow!("Encoder::encode (CPU path): {e}"))
}

fn bgra_to_yuv420(pixels: &[u8], width: u32, height: u32, vk_format: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let bgra = (44..=50).contains(&vk_format);
    let luma = w * h;
    let chroma = (w / 2) * (h / 2);
    let mut yuv = vec![0u8; luma + 2 * chroma];
    let (y, uv) = yuv.split_at_mut(luma);
    let (u, v) = uv.split_at_mut(chroma);
    for row in 0..h {
        for col in 0..w {
            let i = (row * w + col) * 4;
            if i + 2 >= pixels.len() {
                break;
            }
            let (r, g, b) = if bgra {
                (pixels[i + 2] as f32, pixels[i + 1] as f32, pixels[i] as f32)
            } else {
                (pixels[i] as f32, pixels[i + 1] as f32, pixels[i + 2] as f32)
            };
            // BT.709, full range — the same thing the GPU converter is configured
            // to produce and the same thing the stream's colour description
            // declares. This used to be BT.601 limited range, which disagreed with
            // the declaration on both counts: a decoder expanded 16-235 that was
            // never compressed, using the wrong matrix to do it. The fallback is
            // rare enough that nobody would have noticed it looking different
            // from the GPU path.
            let yf = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            y[row * w + col] = yf.round().clamp(0.0, 255.0) as u8;
            if row % 2 == 0 && col % 2 == 0 {
                let ci = (row / 2) * (w / 2) + col / 2;
                // Cb, Cr from the same primaries: (B-Y)/(2(1-Kb)), (R-Y)/(2(1-Kr)).
                u[ci] = ((b - yf) / 1.8556 + 128.0).round().clamp(0.0, 255.0) as u8;
                v[ci] = ((r - yf) / 1.5748 + 128.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    yuv
}

// ─────────────────────────────────────────────────────────────────────────────
//  IPC send thread
// ─────────────────────────────────────────────────────────────────────────────

/// A PyroWave frame as the IPC messages that carry it to the hub.
///
/// The frame index is the encoder's own count, cut to the 32 bits the header
/// has: it only has to tell one frame from the next.
fn pyro_messages(
    frame: &nespyro::EncodedFrame,
    ts_ms: u32,
    width: u16,
    height: u16,
) -> Result<Vec<Vec<u8>>, nesprotocol::pyrowave::ChunkError> {
    nesprotocol::pyrowave::chunk_frame(
        frame.index as u32,
        nesprotocol::pyrowave::FrameMeta {
            ts_ms,
            width,
            height,
        },
        &frame.data,
        &frame.packets,
        frame.critical_packets,
    )
}

/// A finished encode, from whichever encoder made it.
enum Encoded {
    Hw(pixelforge::EncodedPacket),
    Pyro(nespyro::EncodedFrame),
}

struct IpcConfig {
    ipc_path: std::path::PathBuf,
    current_codec: Arc<AtomicU8>,
    needs_reconfig_flag: Arc<AtomicBool>,
    encode_ms: Arc<AtomicU32>,
    /// Frames that never reached the hub, for the stats.
    dropped: Arc<AtomicU32>,
    /// Shared with the encoder thread, which honours it on the next frame.
    idr_requested: Arc<AtomicBool>,
    /// Zero point for wire timestamps.
    epoch: Instant,
    /// For the rate probe to command its own steps.
    ///
    /// The probe has to live where the encoded sizes are, which is here, and
    /// has to drive the bitrate, which happens in the encoder thread -- so it
    /// sends down the same channel every other bitrate change uses. Measuring
    /// through the real path rather than beside it is the point: a probe that
    /// called the encoder directly would not measure the path the controller
    /// will actually use.
    reconfig_tx: mpsc::Sender<EncodeSettingsChange>,
}

fn ipc_send_thread(
    cfg: IpcConfig,
    encoded_rx: mpsc::Receiver<EncodedFrame>,
    shutdown: Arc<AtomicBool>,
    epoch: Instant,
    progress: Arc<Progress>,
) {
    let socket = match UnixDatagram::unbound() {
        Ok(s) => {
            let so_sndbuf: libc::c_int = 4 * 1024 * 1024;
            unsafe {
                libc::setsockopt(
                    s.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    &so_sndbuf as *const _ as *const libc::c_void,
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                );
            }
            // A datagram socket whose peer has stopped reading blocks the
            // sender once its buffer fills, and blocks it forever. This thread
            // is serial and the channel feeding it is two deep, so that stops
            // the encoder thread as well -- the whole capture layer frozen
            // behind one write, which is what a game changing resolution was
            // doing: the consumer pauses to rebuild its decoder, the buffer
            // fills, and nothing here ever returns.
            //
            // Waiting a bounded time and giving up is the right answer for
            // live media anyway. A frame nobody could take for a quarter of a
            // second is a frame not worth having, and intra refresh means the
            // picture recovers continuously rather than waiting for a key
            // frame.
            if let Err(e) = s.set_write_timeout(Some(IPC_WRITE_TIMEOUT)) {
                log::warn!(
                    "IPC socket write timeout could not be set ({e}); a stalled consumer will block capture"
                );
            }
            s
        }
        Err(e) => {
            log::error!("IPC socket create: {e}");
            return;
        }
    };

    // Fixed before the first frame arrives, so every timestamp shares an epoch
    // even though frames are stamped from their own present.
    let start_time = cfg.epoch;
    let mut frame_count: u64 = 0;
    // So a PyroWave encoder short of scratch space is said once per episode.
    let mut scratch_overflowing = false;

    'outer: loop {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }

        // Connect to hub with retry
        loop {
            if shutdown.load(Ordering::Relaxed) {
                break 'outer;
            }
            match socket.connect(&cfg.ipc_path) {
                Ok(()) => {
                    log::info!("IPC connected → {}", cfg.ipc_path.display(),);
                    break;
                }
                Err(e) => {
                    log::warn!(
                        "IPC connect to {} failed (retrying in 2s): {e}",
                        cfg.ipc_path.display()
                    );
                    std::thread::sleep(std::time::Duration::from_secs(2));
                }
            }
        }

        // Send loop
        let mut last_warn = Instant::now();
        let mut error_count: u64 = 0;
        // Set while the consumer is refusing frames, so the recovery is said
        // once as well rather than being left to be inferred from silence.
        let mut blocked_consumer = false;

        // Where this loop's time goes, per second.
        //
        // `encode` in the rate line is the encoder's own GPU time for whichever
        // frame happened to be last, which is not the same thing as how long a
        // frame took to get out of here. This loop is serial — wait for the
        // encoder, build the IPC frame, write the socket — so a spike in any of
        // the three delays every frame behind it. A client measured video
        // datagrams stopping for 43 ms at a time while the present path stayed
        // under 30 ms and audio was untouched, which puts the missing 13 ms
        // somewhere in here, and averages cannot show which part.
        let mut last_out = Instant::now();
        let mut worst_out_gap = std::time::Duration::ZERO;
        let mut worst_queued = std::time::Duration::ZERO;
        let mut worst_awaited = std::time::Duration::ZERO;
        let mut worst_send = std::time::Duration::ZERO;
        let mut worst_key_wait = std::time::Duration::ZERO;
        let mut keyframes: u32 = 0;
        let mut last_pace = Instant::now();
        // Off unless asked for. A sweep takes the bitrate away from whatever
        // else is steering it, so it must never start by accident.
        let mut rate_probe = match std::env::var("NESCAPTURE_RATE_PROBE") {
            Ok(v) if v != "0" && !v.is_empty() => {
                log::info!(
                    "rate probe armed: the encoder's bitrate is under this sweep, not the hub's control"
                );
                Some(crate::rate_probe::RateProbe::new(Instant::now(), 0))
            }
            _ => None,
        };

        loop {
            if shutdown.load(Ordering::Relaxed) {
                break 'outer;
            }
            // Timed apart, because they are different faults with different
            // fixes and one number cannot tell them apart. `queued` is this
            // loop waiting for the capture side to submit anything at all;
            // `awaited` is the encoder finishing work already submitted. A
            // single timer around both reported 40 ms and named neither.
            // Noted every time round, including the timeout path below.
            // Without this the last step recorded was the socket write, so a
            // thread sitting idle here -- because whatever feeds it stopped --
            // reported itself as stuck writing to the socket. A watchdog that
            // names the wrong thread is worse than none: it sends the next
            // hour after the wrong bug.
            progress.note(epoch, 6);
            let recv_start = Instant::now();
            let pending = match encoded_rx.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok(p) => p,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break 'outer,
            };
            let queued = recv_start.elapsed();
            let present_time = pending.present_time;
            let encode_start = Instant::now();
            // The other indefinite wait. An encode that never completes stops
            // this thread, which fills the channel, which stops the encoder
            // thread -- a whole pipeline stalled behind one frame, with
            // nothing said anywhere.
            progress.note(epoch, 4);
            let encoded = match pending.future {
                Pending::Hw(future) => pollster::block_on(future)
                    .map(Encoded::Hw)
                    .map_err(|e| e.to_string()),
                Pending::Pyro(future) => pollster::block_on(future)
                    .map(Encoded::Pyro)
                    .map_err(|e| e.to_string()),
            };
            let awaited = encode_start.elapsed();
            let waited = queued + awaited;
            let encoded = match encoded {
                Ok(e) => e,
                Err(e) => {
                    log::warn!("encoder future receive: {e}");
                    continue;
                }
            };

            // From the present, not from here. Stamping at send time folded
            // however long the frame spent queued for the encoder into the
            // timestamp, so the receiver could not tell capture time from
            // backlog and had nothing honest to pace on.
            let timestamp_ms = present_time
                .saturating_duration_since(start_time)
                .as_millis() as u32;
            // Set FLAG_RECONFIG on the first frame after an encoder reconfig.
            // Clear it after setting so only the first frame is marked. Taken
            // for a PyroWave frame too, which carries no flags, so that the
            // mark cannot outlive the switch and land on a later one.
            let reconfig = cfg.needs_reconfig_flag.swap(false, Ordering::Relaxed);
            let protocol_codec = cfg.current_codec.load(Ordering::Relaxed);
            // The frame's own size: the IPC header has sixteen bits for it.
            let (width, height) = (pending.width as u16, pending.height as u16);

            let (messages, is_key_frame, bytes) = match &encoded {
                Encoded::Hw(pkt) => {
                    if let Some(stats) = &pkt.stats {
                        let enc_ms: f32 = (std::time::Duration::from_nanos(stats.gpu_time_ns)
                            .as_secs_f64()
                            * 1000.0) as f32;
                        cfg.encode_ms.store(enc_ms.to_bits(), Ordering::Relaxed);
                    }
                    let mut flags = if pkt.is_key_frame { FLAG_KEYFRAME } else { 0 };
                    if reconfig {
                        flags |= FLAG_RECONFIG;
                    }
                    let ipc_frame = encode_ipc_frame(
                        STREAM_VIDEO,
                        protocol_codec,
                        flags,
                        timestamp_ms,
                        width,
                        height,
                        &pkt.data,
                    );
                    (vec![ipc_frame], pkt.is_key_frame, pkt.data.len())
                }
                Encoded::Pyro(frame) => {
                    let enc_ms = (frame.stats.gpu_ns() / 1e6) as f32;
                    cfg.encode_ms.store(enc_ms.to_bits(), Ordering::Relaxed);
                    // Said on the edges. It means rate control asked more of
                    // the quantizer's scratch space than it has, so blocks were
                    // lost before the frame ever left this box -- and nothing
                    // downstream can count what was never sent.
                    let overflowed = frame.stats.scratch_overflowed();
                    if overflowed && !scratch_overflowing {
                        log::warn!(
                            "PyroWave encoder ran out of scratch space ({} of {} bytes); \
                             frames are losing blocks",
                            frame.stats.scratch_bytes,
                            frame.stats.scratch_capacity
                        );
                    } else if !overflowed && scratch_overflowing {
                        log::info!("PyroWave encoder has scratch space again");
                    }
                    scratch_overflowing = overflowed;
                    match pyro_messages(frame, timestamp_ms, width, height) {
                        // Every PyroWave frame stands alone, so none is a key
                        // frame in the sense the counters below mean.
                        Ok(messages) => (messages, false, frame.data.len()),
                        Err(e) => {
                            log::warn!("PyroWave frame {} cannot be sent: {e}", frame.index);
                            cfg.dropped.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    }
                }
            };

            if let Some(probe) = rate_probe.as_mut()
                && matches!(encoded, Encoded::Hw(_))
            {
                let now = Instant::now();
                probe.observe(now, bytes as u32, is_key_frame);
                if let Some(kbps) = probe.due_step(now) {
                    log::info!("rate probe: stepping to {kbps} kbps");
                    let change = EncodeSettingsChange {
                        codec: None,
                        rate_control_mode: Some(RateControlMode::Cbr),
                        value: kbps,
                        bit_depth: None,
                        pyro: None,
                    };
                    let _ = cfg.reconfig_tx.send(change);
                }
                if probe.finished() {
                    // One line per rung, said once, at the end. This is the
                    // whole point of the run, not per-tick reporting.
                    log::info!("rate probe: finished");
                    for r in probe.reports() {
                        match r.settle_ms {
                            Some(ms) => log::info!(
                                "rate probe: {} -> {} kbps settled in {} ms ({} frames), steady {:.2}x target, {} keyframe(s) worst {} bytes = {} ms of link",
                                r.from_kbps,
                                r.to_kbps,
                                ms,
                                r.settle_frames.unwrap_or(0),
                                r.steady_ratio,
                                r.keyframes,
                                r.keyframe_bytes,
                                r.keyframe_ms
                            ),
                            None => log::warn!(
                                "rate probe: {} -> {} kbps NEVER settled, steady {:.2}x target, {} keyframe(s) worst {} bytes = {} ms of link",
                                r.from_kbps,
                                r.to_kbps,
                                r.steady_ratio,
                                r.keyframes,
                                r.keyframe_bytes,
                                r.keyframe_ms
                            ),
                        }
                    }
                    match probe.worst_settle_ms() {
                        Some(ms) => log::info!(
                            "rate probe: worst settle {ms} ms -- a control loop cannot usefully run faster than this"
                        ),
                        None => log::warn!(
                            "rate probe: nothing settled; the encoder does not follow its target"
                        ),
                    }
                    rate_probe = None;
                }
            }

            if is_key_frame {
                keyframes += 1;
                worst_key_wait = worst_key_wait.max(waited);
            }
            worst_queued = worst_queued.max(queued);
            worst_awaited = worst_awaited.max(awaited);

            let send_start = Instant::now();
            progress.note(epoch, 5);
            let mut failure = None;
            for message in &messages {
                if let Err(e) = socket.send(message) {
                    failure = Some(e);
                    break;
                }
            }
            if let Some(e) = failure {
                // Said on the edges only. A stalled consumer fails every frame,
                // and sixty identical lines a second bury whatever else is
                // being said about why it stalled.
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut
                {
                    if !blocked_consumer {
                        log::warn!("IPC consumer is not reading; dropping frames until it does");
                        blocked_consumer = true;
                    }
                    // The rest of a PyroWave frame goes with it: the hub
                    // abandons a frame with a message missing anyway.
                    cfg.dropped.fetch_add(1, Ordering::Relaxed);
                    frame_count += 1;
                    continue;
                }
                error_count += 1;
                if last_warn.elapsed() > std::time::Duration::from_secs(5) {
                    log::warn!("IPC send failed ({} frames dropped): {e}", error_count);
                    last_warn = Instant::now();
                }
                // Socket disconnected — reconnect. The frames lost while it
                // was down are gone from the reference chain, so ask for an
                // IDR rather than resuming into a stream the receiver cannot
                // reconstruct.
                cfg.idr_requested.store(true, Ordering::Relaxed);
                log::warn!("IPC disconnected, reconnecting...");
                break;
            }

            if blocked_consumer {
                log::warn!("IPC consumer is reading again");
                blocked_consumer = false;
            }

            worst_send = worst_send.max(send_start.elapsed());
            let out = Instant::now();
            worst_out_gap = worst_out_gap.max(out.duration_since(last_out));
            last_out = out;

            if last_pace.elapsed() >= std::time::Duration::from_secs(1) {
                last_pace = Instant::now();
                log::trace!(
                    "ipc: worst gap between frames out {:.1}ms = worst wait for a \
                     submission {:.1}ms + worst wait for the encoder {:.1}ms, worst \
                     socket send {:.1}ms, {keyframes} keyframe(s) (worst wait on one \
                     {:.1}ms)",
                    worst_out_gap.as_secs_f64() * 1000.0,
                    worst_queued.as_secs_f64() * 1000.0,
                    worst_awaited.as_secs_f64() * 1000.0,
                    worst_send.as_secs_f64() * 1000.0,
                    worst_key_wait.as_secs_f64() * 1000.0,
                );
                worst_out_gap = std::time::Duration::ZERO;
                worst_queued = std::time::Duration::ZERO;
                worst_awaited = std::time::Duration::ZERO;
                worst_send = std::time::Duration::ZERO;
                worst_key_wait = std::time::Duration::ZERO;
                keyframes = 0;
            }

            frame_count += 1;
            if frame_count % 300 == 0 {
                log::trace!("IPC sent {frame_count} frames");
            }
        }
    }

    log::info!("IPC thread exited ({frame_count} frames)");
}

/// Microseconds this box spent stalled on one resource, cumulative since boot.
///
/// `/proc/pressure/<kind>` reports two totals: `some` is time at least one task
/// was blocked on the resource, `full` is time *every* runnable task was. For a
/// stall a player sees, `some` is the one that matters -- the render thread is
/// one task, and it being blocked is enough.
///
/// Returns `None` when the kernel was built without `CONFIG_PSI` or it is off,
/// which is a thing to say once rather than to retry every second.
fn pressure_total_us(kind: &str) -> Option<(u64, u64)> {
    let text = std::fs::read_to_string(format!("/proc/pressure/{kind}")).ok()?;
    let mut some = None;
    let mut full = None;
    for line in text.lines() {
        let total = line
            .split_whitespace()
            .find_map(|f| f.strip_prefix("total="))
            .and_then(|v| v.parse::<u64>().ok());
        if line.starts_with("some") {
            some = total;
        } else if line.starts_with("full") {
            full = total;
        }
    }
    // `cpu` has no `full` line on most kernels, so its absence is not a failure.
    Some((some?, full.unwrap_or(0)))
}

/// What to tell the clients this stream's colour is.
///
/// The space comes from what capture resolved for the frames it encoded, not
/// from the compositor's declaration. Those differ, and when they do the
/// resolved one is right: the swapchain has the last word wherever it names a
/// space, and only a pass-through swapchain defers. A game leaving HDR builds
/// a plain sRGB swapchain that says so outright, which is the case that broke
/// -- the compositor's view of the surface stayed HDR, so a client told only
/// that kept presenting sRGB frames through a PQ swapchain.
///
/// The mastering numbers still come from the compositor, which is the only
/// side that has them, and only where the resolved space can carry them. An
/// SDR stream reports none: its brightness is the display's business, and
/// leaving HDR's numbers attached would describe a picture that is no longer
/// being sent.
fn stream_colour(
    declared: &std::sync::Mutex<Option<nesprotocol::SurfaceColor>>,
    resolved: &AtomicU32,
) -> Option<nesprotocol::SurfaceColor> {
    let space = match resolved.load(Ordering::Relaxed) {
        u32::MAX => return None,
        VK_COLOR_SPACE_HDR10_ST2084_EXT => nesprotocol::SURFACE_COLOR_BT2020_PQ,
        _ => nesprotocol::SURFACE_COLOR_SRGB,
    };
    if space == nesprotocol::SURFACE_COLOR_SRGB {
        return Some(nesprotocol::SurfaceColor {
            space,
            ..Default::default()
        });
    }
    let mastered = declared.lock().ok().and_then(|d| *d);
    Some(nesprotocol::SurfaceColor {
        space,
        ..mastered.unwrap_or_default()
    })
}

fn stats_sender_thread(
    capture_fps: Arc<AtomicU32>,
    encode_avg_ms: Arc<AtomicU32>,
    capture_ms: Arc<AtomicU32>,
    dropped_frames: Arc<AtomicU32>,
    present_attempts: Arc<AtomicU32>,
    capture_attempts: Arc<AtomicU32>,
    timing: Arc<crate::timing::PresentTiming>,
    declared_surface: Arc<std::sync::Mutex<Option<nesprotocol::SurfaceColor>>>,
    stream_colorspace: Arc<AtomicU32>,
    ipc_path: std::path::PathBuf,
    shutdown: Arc<AtomicBool>,
) {
    // Optional, where it used to end the thread. The socket only exists when a
    // hub is listening, and this thread now also writes the per-second rate line
    // that says where frames are going — which is wanted most in exactly the
    // bare runs that have no hub.
    let socket = match std::os::unix::net::UnixDatagram::unbound() {
        Ok(s) if s.connect(&ipc_path).is_ok() => {
            log::info!("stats sender → {}", ipc_path.display());
            Some(s)
        }
        Ok(_) => {
            log::warn!("stats socket connect failed; rates are logged but not sent to the hub");
            None
        }
        Err(e) => {
            log::error!("stats socket create: {e}; rates are logged only");
            None
        }
    };

    // What the box itself was stalled on, second by second.
    //
    // Every stage of the pipeline has now been measured and is clean; what is
    // left is the game's own frame time, which spikes to 29 ms about once a
    // second in one title and never in another on the identical path. That is
    // no longer a question about this code, and guessing at it from outside is
    // how a week goes. The kernel already knows: PSI attributes a stall to cpu,
    // io or memory, and the answer decides whether to look at the host's
    // scheduling, the guest's storage, or its memory sizing.
    let mut prev_pressure: Option<[(u64, u64); 3]> = None;
    let mut pressure_said_missing = false;
    let mut last_colour: Option<nesprotocol::SurfaceColor> = None;

    // The loop runs ten times a second and the statistics every tenth pass, so
    // they keep the per-second window their counters are reset on. The colour
    // is checked every pass, because it has to reach the clients before the
    // frames it describes do: a client still reading a stream as HDR while SDR
    // frames arrive measures sRGB white as if it were PQ, which is ten
    // thousand nits.
    const PASSES_PER_SECOND: u64 = 10;
    let mut pass: u64 = 0;

    loop {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        pass += 1;
        let second = pass.is_multiple_of(PASSES_PER_SECOND);

        // On a change immediately, and once a second regardless. The heartbeat
        // is for the client that joined after the compositor last spoke, which
        // would otherwise never hear it; sending only on change would mean
        // tracking who has been told.
        if let Some(socket) = socket.as_ref()
            && let Some(colour) = stream_colour(&declared_surface, &stream_colorspace)
            && (second || last_colour != Some(colour))
        {
            last_colour = Some(colour);
            let mut payload = vec![nesprotocol::MSG_SURFACE_COLOR];
            nesprotocol::encode_surface_color(&mut payload, &colour);
            let _ = socket.send(&payload);
        }

        if !second {
            continue;
        }

        let raw_fps = capture_fps.load(Ordering::Relaxed);
        let fps = raw_fps.min(255) as u8;
        capture_fps.store(0, Ordering::Relaxed);
        let enc_bits = encode_avg_ms.swap(0, Ordering::Relaxed);
        let enc_ms = f32::from_bits(enc_bits);
        let cap_ms = f32::from_bits(capture_ms.swap(0, Ordering::Relaxed));
        let dropped = dropped_frames.swap(0, Ordering::Relaxed);
        let pa = present_attempts.swap(0, Ordering::Relaxed);
        let ca = capture_attempts.swap(0, Ordering::Relaxed);

        let starved = crate::slots::SLOT_STARVED.swap(0, Ordering::Relaxed);

        // Logged as well as sent, because the socket goes to the desktop app
        // and the question this answers is asked from inside the container.
        // The three rates are the whole diagnosis: `present` is what the game
        // produced, `admitted` is what the gate let through, and `encoded` is
        // what reached the encoder. `present` below target means the game is
        // the bottleneck and nothing here can help it; `admitted` above
        // `encoded` with `starved` non-zero means the encoder is not returning
        // slots fast enough and the capture rate follows it down.
        // Where the present path's time went, for the second just ended. A
        // hitch lands in exactly one of these three and that names its owner:
        // `gap` is the game's own frame time with this layer excluded, `layer`
        // is this layer's code on both sides of the down-call, `down` is the
        // driver, WSI and compositor.
        let (gap_avg, gap_max) = timing.gap.take();
        let (layer_avg, layer_max) = timing.layer.take();
        let (down_avg, down_max) = timing.down.take();
        let (blit_avg, blit_max) = timing.blit.take();
        let (acq_avg, acq_max) = timing.acquire.take();
        let (hold_avg, hold_max) = timing.hold.take();
        let long_gaps = timing.take_long_gaps();

        log::trace!(
            "present {pa}/s, admitted {ca}/s, encoded {raw_fps}/s, \
             starved {starved}, dropped {dropped}, capture {cap_ms:.1}ms, \
             encode {enc_ms:.1}ms"
        );
        log::trace!(
            "gap {gap_avg:.1}/{gap_max:.1}ms, layer {layer_avg:.2}/{layer_max:.2}ms, \
             down {down_avg:.2}/{down_max:.2}ms, acquire {acq_avg:.1}/{acq_max:.1}ms, \
             hold {hold_avg:.2}/{hold_max:.2}ms, blit-gpu {blit_avg:.3}/{blit_max:.3}ms \
             (avg/max), hitches {long_gaps}"
        );

        match ["cpu", "io", "memory"]
            .iter()
            .map(|k| pressure_total_us(k))
            .collect::<Option<Vec<_>>>()
            .and_then(|v| <[(u64, u64); 3]>::try_from(v.as_slice()).ok())
        {
            Some(now) => {
                if let Some(before) = prev_pressure {
                    // Printed as milliseconds stalled in the second just ended,
                    // which is the same unit as everything else on these lines
                    // and directly comparable with `gap`.
                    let ms = |i: usize, full: bool| {
                        let (s_now, f_now) = now[i];
                        let (s_before, f_before) = before[i];
                        let (a, b) = if full {
                            (f_now, f_before)
                        } else {
                            (s_now, s_before)
                        };
                        a.saturating_sub(b) as f64 / 1000.0
                    };
                    log::trace!(
                        "pressure: cpu {:.1}ms, io {:.1}/{:.1}ms, memory {:.1}/{:.1}ms \
                         (some/full, stalled in the last second)",
                        ms(0, false),
                        ms(1, false),
                        ms(1, true),
                        ms(2, false),
                        ms(2, true),
                    );
                }
                prev_pressure = Some(now);
            }
            None if !pressure_said_missing => {
                log::trace!(
                    "pressure: /proc/pressure is unreadable, so this guest cannot say \
                     whether a stall was cpu, io or memory (CONFIG_PSI off, or psi=0)"
                );
                pressure_said_missing = true;
            }
            None => {}
        }

        if let Some(ref socket) = socket {
            let mut buf = Vec::with_capacity(22);
            nesprotocol::stats::encode_nescapture_stats(
                &mut buf, fps, enc_ms, dropped, pa, ca, cap_ms,
            );
            let _ = socket.send(&buf);
        }
    }

    log::info!("stats sender exited");
}

#[cfg(test)]
mod tests {
    use super::*;
    use ash::vk::ColorSpaceKHR as Cs;
    use pixelforge::ColorDescription;

    /// The colour space values were once written out by hand and two were wrong,
    /// which routed every HDR swapchain into the SDR arm silently. Deriving them
    /// from `ash` is the fix; this pins the behaviour that depended on them.
    #[test]
    fn a2r10g10b10_has_no_input_format() {
        // 58 is offered by a WSI layer's HDR pairs and by the compositor's
        // dmabuf list, and the converter has no red-first 10-bit input. It has
        // to come back None: the old fallback read it as eight-bit BGRA.
        assert_eq!(vk_format_to_input_format(58), None);
    }

    #[test]
    fn unmapped_formats_are_refused_rather_than_defaulted() {
        // A format nobody has taught the converter about must not quietly
        // become BGRA. Picked from the depth/stencil range, which no swapchain
        // uses, so this stays true as colour formats get added.
        for vk_format in [124u32, 125, 126, 129] {
            assert_eq!(
                vk_format_to_input_format(vk_format),
                None,
                "VkFormat {vk_format} should be refused, not defaulted"
            );
        }
    }

    #[test]
    fn hdr_formats_map_to_their_converter_inputs() {
        // The two pairs a WSI layer injects that we can actually consume.
        assert_eq!(
            vk_format_to_input_format(64),
            Some(InputFormat::ABGR2101010),
            "A2B10G10R10_UNORM_PACK32 carries HDR10 PQ"
        );
        assert_eq!(
            vk_format_to_input_format(97),
            Some(InputFormat::RGBA16F),
            "R16G16B16A16_SFLOAT carries scRGB linear"
        );
    }

    /// A description for one colour space, through the same path the encoder
    /// uses. The geometry and formats are irrelevant to the answer.
    fn description(vk_colorspace: u32) -> ColorDescription {
        converter_config(
            1920,
            1080,
            InputFormat::BGRA,
            OutputFormat::NV12,
            vk_colorspace,
        )
        .color_description()
        .expect("every source we accept has an encodable stream")
    }

    #[test]
    fn hdr_colour_spaces_are_already_pq() {
        for cs in [Cs::HDR10_ST2084_EXT, Cs::HDR10_HLG_EXT] {
            let raw = cs.as_raw() as u32;
            assert_eq!(
                vk_colorspace_to_source_spec(raw),
                ColorSpec::Bt2020Pq,
                "{cs:?} must convert as BT.2020 PQ, not BT.709"
            );
            assert_eq!(
                description(raw),
                ColorDescription::bt2020_pq().with_full_range(true),
                "{cs:?}"
            );
        }
    }

    /// Linear swapchains must not be run through an inverse sRGB EOTF on the way
    /// to PQ, and they are not the same linear space as each other.
    #[test]
    fn the_two_linear_spaces_are_told_apart() {
        // They used to share an arm: there was no source for linear light on
        // BT.2020 primaries, so BT2020_LINEAR borrowed scRGB's and took a gamut
        // error to avoid a gamma one. Splitting source from target gives it one.
        assert_eq!(
            vk_colorspace_to_source_spec(Cs::EXTENDED_SRGB_LINEAR_EXT.as_raw() as u32),
            ColorSpec::Bt709Linear,
        );
        assert_eq!(
            vk_colorspace_to_source_spec(Cs::BT2020_LINEAR_EXT.as_raw() as u32),
            ColorSpec::Bt2020Linear,
        );
        // Both still leave as HDR10: video cannot carry linear light.
        for cs in [Cs::EXTENDED_SRGB_LINEAR_EXT, Cs::BT2020_LINEAR_EXT] {
            let raw = cs.as_raw() as u32;
            assert_eq!(
                stream_spec(vk_colorspace_to_source_spec(raw)),
                ColorSpec::Bt2020Pq,
                "{cs:?}"
            );
            assert!(
                stream_spec(vk_colorspace_to_source_spec(raw)).is_encodable(),
                "{cs:?}"
            );
        }
    }

    /// scRGB is linear with 1.0 at 80 nits; gamma-encoded sRGB puts white at the
    /// BT.2408 reference of 203.
    #[test]
    fn scrgb_white_is_not_the_srgb_reference() {
        assert_eq!(ColorSpec::Bt709Linear.reference_white_nits(), Some(80.0));
        assert_eq!(ColorSpec::Srgb.reference_white_nits(), Some(203.0));
        assert_eq!(
            vk_colorspace_to_source_spec(Cs::EXTENDED_SRGB_LINEAR_EXT.as_raw() as u32)
                .reference_white_nits(),
            Some(80.0),
        );
        // BT.2020 linear now answers 203 rather than scRGB's 80, because it is
        // no longer pretending to be scRGB. That is a deliberate change of
        // behaviour: 80 was a side effect of the borrowed arm, not a decision
        // about this space.
        assert_eq!(
            vk_colorspace_to_source_spec(Cs::BT2020_LINEAR_EXT.as_raw() as u32)
                .reference_white_nits(),
            Some(203.0),
        );
        // PQ already carries absolute brightness, so there is nothing to map.
        assert_eq!(ColorSpec::Bt2020Pq.reference_white_nits(), None);
    }

    /// The matrix and transfer the shader applies and the ones the VUI declares
    /// come from one config, so they cannot disagree.
    #[test]
    fn conversion_and_declaration_agree() {
        for cs in [
            Cs::SRGB_NONLINEAR,
            Cs::PASS_THROUGH_EXT,
            Cs::HDR10_ST2084_EXT,
            Cs::HDR10_HLG_EXT,
            Cs::EXTENDED_SRGB_LINEAR_EXT,
            Cs::BT2020_LINEAR_EXT,
        ] {
            let raw = cs.as_raw() as u32;
            let desc = description(raw);
            let writes_bt2020 = stream_spec(vk_colorspace_to_source_spec(raw)) != ColorSpec::Srgb;
            assert_eq!(desc.is_hdr(), writes_bt2020, "{cs:?}");
            assert_eq!(
                desc,
                if writes_bt2020 {
                    ColorDescription::bt2020_pq().with_full_range(true)
                } else {
                    ColorDescription::bt709().with_full_range(true)
                },
                "{cs:?}"
            );
        }
    }

    #[test]
    fn sdr_colour_spaces_stay_on_bt709() {
        for cs in [Cs::SRGB_NONLINEAR, Cs::PASS_THROUGH_EXT] {
            let raw = cs.as_raw() as u32;
            assert_eq!(vk_colorspace_to_source_spec(raw), ColorSpec::Srgb, "{cs:?}");
            assert_eq!(stream_spec(ColorSpec::Srgb), ColorSpec::Srgb);
        }
    }

    /// The CPU fallback has to agree with the declaration too. A flat grey of 51
    /// is the value that exposed the GPU path's range bug on real hardware: full
    /// range encodes it as Y=51, limited range as Y=60. The stream says full.
    #[test]
    fn cpu_fallback_is_full_range_bt709() {
        // 4x2 of solid RGB(51,51,51); vk_format 44 selects the BGRA branch.
        let px = vec![51u8; 4 * 2 * 4];
        let yuv = bgra_to_yuv420(&px, 4, 2, 44);
        for (i, &y) in yuv[..8].iter().enumerate() {
            assert_eq!(
                y, 51,
                "luma[{i}] should be 51 full-range, not 60 limited-range"
            );
        }
        // Achromatic input must sit at the chroma centre.
        for &c in &yuv[8..] {
            assert!((c as i32 - 128).abs() <= 1, "grey must be neutral, got {c}");
        }
    }

    /// Saturated primaries must not be clamped into the limited-range box.
    #[test]
    fn cpu_fallback_uses_the_full_code_range() {
        let white = vec![255u8; 4 * 2 * 4];
        assert_eq!(
            bgra_to_yuv420(&white, 4, 2, 44)[0],
            255,
            "white must reach 255"
        );
        let black = vec![0u8; 4 * 2 * 4];
        assert_eq!(bgra_to_yuv420(&black, 4, 2, 44)[0], 0, "black must reach 0");
    }

    /// The converter is configured full-range unconditionally, so every colour
    /// description handed to the encoder has to say so. A limited-range tag over
    /// full-range samples is expanded again by the decoder.
    #[test]
    fn every_colour_description_is_full_range() {
        for cs in [
            Cs::SRGB_NONLINEAR,
            Cs::HDR10_ST2084_EXT,
            Cs::HDR10_HLG_EXT,
            Cs::EXTENDED_SRGB_LINEAR_EXT,
            Cs::PASS_THROUGH_EXT,
        ] {
            assert!(
                description(cs.as_raw() as u32).full_range,
                "{cs:?} produced a limited-range description"
            );
        }
    }
}

#[cfg(test)]
mod source_spec_tests {
    use super::{source_spec, stream_spec};
    use ash::vk::ColorSpaceKHR as Cs;
    use pixelforge::{ColorSpec, InputFormat};

    fn raw(cs: Cs) -> u32 {
        cs.as_raw() as u32
    }

    /// The bug this exists for, measured rather than argued: Control through
    /// wine hands a float16 swapchain declared BT.2020 PQ, and a probe of its
    /// frames found components up to 2.54. PQ cannot represent that, so the
    /// buffer is scRGB and the declaration is about the volume, not the
    /// encoding. Believing it made the converter skip the transfer entirely.
    #[test]
    fn a_float_surface_declared_pq_is_scrgb() {
        assert_eq!(
            source_spec(raw(Cs::HDR10_ST2084_EXT), InputFormat::RGBA16F),
            ColorSpec::Bt709Linear
        );
        // And the stream is still HDR10, because linear light is not encodable.
        assert_eq!(stream_spec(ColorSpec::Bt709Linear), ColorSpec::Bt2020Pq);
    }

    /// An integer surface can carry an encoded transfer, so there the
    /// declaration is the answer and nothing overrides it.
    #[test]
    fn an_integer_surface_declared_pq_really_is_pq() {
        for fmt in [InputFormat::ABGR2101010, InputFormat::BGRA] {
            assert_eq!(
                source_spec(raw(Cs::HDR10_ST2084_EXT), fmt),
                ColorSpec::Bt2020Pq,
                "{fmt:?}"
            );
        }
    }

    /// A float surface that declares linear already agrees, and must keep the
    /// primaries it named -- BT.2020 linear is not scRGB.
    #[test]
    fn a_float_surface_that_declares_linear_keeps_its_primaries() {
        assert_eq!(
            source_spec(raw(Cs::EXTENDED_SRGB_LINEAR_EXT), InputFormat::RGBA16F),
            ColorSpec::Bt709Linear
        );
        assert_eq!(
            source_spec(raw(Cs::BT2020_LINEAR_EXT), InputFormat::RGBA16F),
            ColorSpec::Bt2020Linear
        );
    }

    /// Float samples with nothing said about them are still linear: no float
    /// convention stores an encoded curve, so reading them as sRGB applies an
    /// inverse EOTF to data that never had one.
    #[test]
    fn float_samples_are_linear_even_when_nothing_says_so() {
        assert_eq!(
            source_spec(raw(Cs::SRGB_NONLINEAR), InputFormat::RGBA16F),
            ColorSpec::Bt709Linear
        );
    }

    /// The ordinary SDR path is untouched.
    #[test]
    fn eight_bit_srgb_is_left_alone() {
        assert_eq!(
            source_spec(raw(Cs::SRGB_NONLINEAR), InputFormat::BGRA),
            ColorSpec::Srgb
        );
        assert_eq!(stream_spec(ColorSpec::Srgb), ColorSpec::Srgb);
    }
}

#[cfg(test)]
mod surface_colour_tests {
    use super::{
        VK_COLOR_SPACE_HDR10_ST2084_EXT, VK_COLOR_SPACE_PASS_THROUGH_EXT,
        VK_COLOR_SPACE_SRGB_NONLINEAR_KHR, effective_colorspace, surface_color_to_vk,
        vk_colorspace_to_source_spec,
    };
    use pixelforge::ColorSpec;

    /// The case this exists for: a Windows title turning HDR on through wine
    /// gets a swapchain that says nothing and a surface declared BT.2020 PQ.
    /// Read from the swapchain alone it encodes as SDR, which is what it did.
    #[test]
    fn pass_through_takes_what_the_compositor_was_told() {
        let declared = surface_color_to_vk(nesprotocol::SURFACE_COLOR_BT2020_PQ);
        let effective = effective_colorspace(VK_COLOR_SPACE_PASS_THROUGH_EXT, Some(declared));
        assert_eq!(effective, VK_COLOR_SPACE_HDR10_ST2084_EXT);
        assert_eq!(vk_colorspace_to_source_spec(effective), ColorSpec::Bt2020Pq);
    }

    /// A swapchain that names a colour space is the authority. The compositor
    /// is told about a surface, which may carry something else entirely, so
    /// letting it override a swapchain that has spoken would be guessing.
    #[test]
    fn a_swapchain_that_names_one_is_not_overridden() {
        let declared = surface_color_to_vk(nesprotocol::SURFACE_COLOR_BT2020_PQ);
        assert_eq!(
            effective_colorspace(VK_COLOR_SPACE_SRGB_NONLINEAR_KHR, Some(declared)),
            VK_COLOR_SPACE_SRGB_NONLINEAR_KHR
        );
        assert_eq!(
            effective_colorspace(VK_COLOR_SPACE_HDR10_ST2084_EXT, Some(declared)),
            VK_COLOR_SPACE_HDR10_ST2084_EXT
        );
    }

    /// Nothing said yet is the first few frames of every session, and it must
    /// read as the swapchain's own answer rather than as HDR.
    #[test]
    fn pass_through_with_nothing_declared_stays_as_it_is() {
        assert_eq!(
            effective_colorspace(VK_COLOR_SPACE_PASS_THROUGH_EXT, None),
            VK_COLOR_SPACE_PASS_THROUGH_EXT
        );
        assert_eq!(
            vk_colorspace_to_source_spec(VK_COLOR_SPACE_PASS_THROUGH_EXT),
            ColorSpec::Srgb
        );
    }

    /// An SDR surface says so, and must not be read as "said nothing" -- that
    /// is the difference between a deliberate answer and a missing one.
    #[test]
    fn an_sdr_surface_is_an_answer() {
        let declared = surface_color_to_vk(nesprotocol::SURFACE_COLOR_SRGB);
        assert_eq!(declared, VK_COLOR_SPACE_SRGB_NONLINEAR_KHR);
        assert_eq!(
            effective_colorspace(VK_COLOR_SPACE_PASS_THROUGH_EXT, Some(declared)),
            VK_COLOR_SPACE_SRGB_NONLINEAR_KHR
        );
    }

    /// An unknown space from a newer compositor reads as SDR rather than as
    /// something unencodable.
    #[test]
    fn an_unknown_surface_colour_falls_back_to_sdr() {
        assert_eq!(surface_color_to_vk(200), VK_COLOR_SPACE_SRGB_NONLINEAR_KHR);
    }
}

#[cfg(test)]
mod encoder_identity_tests {
    use super::encoder_still_serves;
    use pixelforge::{EncodeBitDepth, InputFormat, PixelFormat};

    const SDR: u32 = 0;
    type Identity = (u32, u32, EncodeBitDepth, PixelFormat, u32, InputFormat);
    const HD: Identity = (
        1920,
        1080,
        EncodeBitDepth::Eight,
        PixelFormat::Yuv420,
        SDR,
        InputFormat::BGRA,
    );

    #[test]
    fn an_unchanged_frame_reuses_the_encoder() {
        assert!(encoder_still_serves(HD, HD));
    }

    #[test]
    fn a_resolution_change_rebuilds_in_either_direction() {
        // The regression. Shrinking left the encoder sending the old geometry
        // with stale margins; growing had no surface big enough for the frame.
        let smaller = (
            1280,
            720,
            EncodeBitDepth::Eight,
            PixelFormat::Yuv420,
            SDR,
            InputFormat::BGRA,
        );
        assert!(!encoder_still_serves(HD, smaller));
        assert!(!encoder_still_serves(smaller, HD));
    }

    #[test]
    fn one_axis_moving_is_still_a_change() {
        assert!(!encoder_still_serves(
            HD,
            (
                1920,
                720,
                EncodeBitDepth::Eight,
                PixelFormat::Yuv420,
                SDR,
                InputFormat::BGRA
            )
        ));
        assert!(!encoder_still_serves(
            HD,
            (
                1280,
                1080,
                EncodeBitDepth::Eight,
                PixelFormat::Yuv420,
                SDR,
                InputFormat::BGRA
            )
        ));
    }

    /// The regression this guards, seen in Cyberpunk switching from its HDR10
    /// mode to its scRGB one. Both are HDR, both declare BT.2020 PQ to the
    /// compositor, both are ten bit at the same size -- so every other part of
    /// the identity matched and the encoder was reused. Its converter reads a
    /// fixed bytes-per-pixel, and a packed 10-bit surface is four where a
    /// float16 one is eight, so every row was read at half its length: the
    /// picture came out sheared into stripes rather than merely the wrong
    /// colour.
    #[test]
    fn a_surface_format_change_rebuilds_even_when_nothing_else_moves() {
        let float16 = (
            1920,
            1080,
            EncodeBitDepth::Eight,
            PixelFormat::Yuv420,
            SDR,
            InputFormat::RGBA16F,
        );
        assert!(!encoder_still_serves(HD, float16));
        assert!(!encoder_still_serves(float16, HD));
    }

    /// Specifically the pair that did it: the same colour space either way,
    /// because pass-through defers to what the compositor was told and the
    /// compositor was told PQ both times.
    #[test]
    fn packed_ten_bit_and_float16_are_not_the_same_surface() {
        const PQ: u32 = 1000104;
        let packed = (
            1920,
            1080,
            EncodeBitDepth::Ten,
            PixelFormat::Yuv420,
            PQ,
            InputFormat::ABGR2101010,
        );
        let float16 = (
            1920,
            1080,
            EncodeBitDepth::Ten,
            PixelFormat::Yuv420,
            PQ,
            InputFormat::RGBA16F,
        );
        assert!(!encoder_still_serves(packed, float16));
    }

    #[test]
    fn depth_and_pixel_format_still_rebuild() {
        assert!(!encoder_still_serves(
            HD,
            (
                1920,
                1080,
                EncodeBitDepth::Ten,
                PixelFormat::Yuv420,
                SDR,
                InputFormat::BGRA
            )
        ));
        assert!(!encoder_still_serves(
            HD,
            (
                1920,
                1080,
                EncodeBitDepth::Eight,
                PixelFormat::Yuv444,
                SDR,
                InputFormat::BGRA
            )
        ));
    }
}

#[cfg(test)]
mod depth_tests {
    use super::{HwCodec, depth_for_codec};
    use pixelforge::EncodeBitDepth;

    #[test]
    fn h264_is_never_asked_for_ten_bit() {
        // There is no H.264 ten-bit encode to ask for. Asking does not produce a
        // worse stream, it produces ERROR_VIDEO_PROFILE_CODEC_NOT_SUPPORTED_KHR
        // and no stream at all -- which is what the game Control caused by
        // opening a ten-bit swapchain.
        let mut warned = false;
        assert_eq!(
            depth_for_codec(HwCodec::H264, EncodeBitDepth::Ten, &mut warned),
            EncodeBitDepth::Eight,
        );
        assert!(warned, "it was clamped silently");
    }

    #[test]
    fn the_refusal_is_said_once_and_not_per_frame() {
        let mut warned = false;
        for _ in 0..600 {
            depth_for_codec(HwCodec::H264, EncodeBitDepth::Ten, &mut warned);
        }
        assert!(warned);
    }

    #[test]
    fn the_codecs_that_have_ten_bit_keep_it() {
        let mut warned = false;
        for codec in [HwCodec::H265, HwCodec::AV1] {
            assert_eq!(
                depth_for_codec(codec, EncodeBitDepth::Ten, &mut warned),
                EncodeBitDepth::Ten,
                "{codec:?} lost its ten-bit",
            );
            assert!(!warned);
        }
    }

    #[test]
    fn eight_bit_passes_through_every_codec() {
        let mut warned = false;
        for codec in [HwCodec::H264, HwCodec::H265, HwCodec::AV1] {
            assert_eq!(
                depth_for_codec(codec, EncodeBitDepth::Eight, &mut warned),
                EncodeBitDepth::Eight,
            );
            assert!(!warned, "{codec:?} warned about a depth it supports");
        }
    }

    #[test]
    fn moving_off_h264_lets_the_warning_be_said_again() {
        // The flag is about not repeating one refusal, not about never
        // mentioning it twice in a session: a codec switch is a new situation.
        let mut warned = false;
        depth_for_codec(HwCodec::H264, EncodeBitDepth::Ten, &mut warned);
        assert!(warned);
        depth_for_codec(HwCodec::AV1, EncodeBitDepth::Ten, &mut warned);
        assert!(!warned);
        depth_for_codec(HwCodec::H264, EncodeBitDepth::Ten, &mut warned);
        assert!(warned);
    }
}

#[cfg(test)]
mod bitrate_only_tests {
    use super::{
        HwCodec, RateControl, StreamCodec, bitrate_only_change, changes_nothing, negotiated,
    };

    use crate::encode::EncodeSettingsChange;
    use pixelforge::{EncodeBitDepth, RateControlMode};

    fn change(
        mode: RateControlMode,
        value: u32,
        codec: Option<HwCodec>,
        bit_depth: Option<EncodeBitDepth>,
    ) -> EncodeSettingsChange {
        EncodeSettingsChange {
            codec: codec.map(StreamCodec::Hw),
            rate_control_mode: Some(mode),
            value,
            bit_depth,
            pyro: None,
        }
    }

    /// The running encode for these: CBR at 8 Mbps, H.264, no depth override.
    fn running(c: &EncodeSettingsChange) -> Option<u32> {
        bitrate_only_change(c, CBR_8M, Some(StreamCodec::Hw(HwCodec::H264)), None)
    }

    fn caps(pairs: &[(u8, u8)]) -> nesprotocol::ClientCaps {
        pairs
            .iter()
            .fold(nesprotocol::ClientCaps::empty(), |acc, &(c, d)| {
                acc.with(c, d)
            })
    }

    /// A device that encodes all three, ten bits on everything but H.264.
    fn full_host() -> nesprotocol::ClientCaps {
        caps(&[
            (nesprotocol::CODEC_AV1, nesprotocol::DEPTH_8),
            (nesprotocol::CODEC_AV1, nesprotocol::DEPTH_10),
            (nesprotocol::CODEC_H265, nesprotocol::DEPTH_8),
            (nesprotocol::CODEC_H265, nesprotocol::DEPTH_10),
            (nesprotocol::CODEC_H264, nesprotocol::DEPTH_8),
        ])
    }

    /// The whole point: a client with no AV1 decoder gets H.265 rather than a
    /// black screen.
    #[test]
    fn a_client_without_av1_is_moved_off_it() {
        let client = caps(&[
            (nesprotocol::CODEC_H265, nesprotocol::DEPTH_8),
            (nesprotocol::CODEC_H265, nesprotocol::DEPTH_10),
            (nesprotocol::CODEC_H264, nesprotocol::DEPTH_8),
        ]);
        assert_eq!(
            negotiated(client, full_host(), None),
            Some((HwCodec::H265, EncodeBitDepth::Ten))
        );
    }

    #[test]
    fn a_client_with_only_h264_is_moved_all_the_way_down() {
        let client = caps(&[(nesprotocol::CODEC_H264, nesprotocol::DEPTH_8)]);
        assert_eq!(
            negotiated(client, full_host(), None),
            Some((HwCodec::H264, EncodeBitDepth::Eight))
        );
    }

    /// An operator who names a codec keeps it, even against a client that
    /// cannot decode it. Second-guessing an explicit setting is worse than the
    /// black screen, which is at least visible.
    #[test]
    fn a_forced_codec_is_not_negotiated_away() {
        let client = caps(&[(nesprotocol::CODEC_H264, nesprotocol::DEPTH_8)]);
        assert_eq!(negotiated(client, full_host(), Some("av1")), None);
    }

    /// A client that said nothing, or shares nothing, leaves the stream alone.
    #[test]
    fn nothing_in_common_changes_nothing() {
        assert_eq!(
            negotiated(nesprotocol::ClientCaps::empty(), full_host(), None),
            None
        );
        let av1_only = caps(&[(nesprotocol::CODEC_AV1, nesprotocol::DEPTH_8)]);
        let h264_client = caps(&[(nesprotocol::CODEC_H264, nesprotocol::DEPTH_8)]);
        assert_eq!(negotiated(h264_client, av1_only, None), None);
    }

    /// A negotiation landing where the encoder already is must not rebuild:
    /// every rebuild costs an IDR, and this message arrives on every connect.
    #[test]
    fn asking_for_the_current_settings_is_a_no_op() {
        let same = EncodeSettingsChange {
            codec: Some(StreamCodec::Hw(HwCodec::AV1)),
            rate_control_mode: None,
            value: 0,
            bit_depth: Some(EncodeBitDepth::Ten),
            pyro: None,
        };
        assert!(changes_nothing(
            &same,
            Some(StreamCodec::Hw(HwCodec::AV1)),
            Some(EncodeBitDepth::Ten),
            None
        ));
        assert!(!changes_nothing(
            &same,
            Some(StreamCodec::Hw(HwCodec::H265)),
            Some(EncodeBitDepth::Ten),
            None
        ));
        assert!(!changes_nothing(
            &same,
            Some(StreamCodec::Hw(HwCodec::AV1)),
            Some(EncodeBitDepth::Eight),
            None
        ));
    }

    /// No override recorded means the default, which is eight bits -- so a
    /// request for eight is a no-op and one for ten is not.
    #[test]
    fn an_unset_depth_reads_as_eight_bits() {
        let eight = EncodeSettingsChange {
            codec: None,
            rate_control_mode: None,
            value: 0,
            bit_depth: Some(EncodeBitDepth::Eight),
            pyro: None,
        };
        assert!(changes_nothing(
            &eight,
            Some(StreamCodec::Hw(HwCodec::AV1)),
            None,
            None
        ));
        let ten = EncodeSettingsChange {
            bit_depth: Some(EncodeBitDepth::Ten),
            ..eight.clone()
        };
        assert!(!changes_nothing(
            &ten,
            Some(StreamCodec::Hw(HwCodec::AV1)),
            None,
            None
        ));
    }

    /// A rate-control change is never a no-op, whatever else it carries.
    #[test]
    fn a_rate_control_change_always_counts() {
        let rc = EncodeSettingsChange {
            codec: Some(StreamCodec::Hw(HwCodec::AV1)),
            rate_control_mode: Some(RateControlMode::Cbr),
            value: 5_000,
            bit_depth: Some(EncodeBitDepth::Ten),
            pyro: None,
        };
        assert!(!changes_nothing(
            &rc,
            Some(StreamCodec::Hw(HwCodec::AV1)),
            Some(EncodeBitDepth::Ten),
            None
        ));
    }

    /// What a client sends on connect to say what it can decode: a depth, and
    /// nothing else. It must not read as a bitrate change, or the rebuild it
    /// needs would be skipped in favour of a live retune to zero.
    #[test]
    fn a_depth_only_change_is_not_a_bitrate_change() {
        let depth_only = EncodeSettingsChange {
            codec: None,
            rate_control_mode: None,
            value: 0,
            bit_depth: Some(EncodeBitDepth::Ten),
            pyro: None,
        };
        assert_eq!(
            running(&depth_only),
            None,
            "a change that names no rate control cannot be retuned live"
        );
    }

    /// And the wire form of it decodes to exactly that.
    #[test]
    fn the_depth_only_payload_names_no_rate_control() {
        let mut buf = Vec::new();
        nesprotocol::encode_depth_only(&mut buf, nesprotocol::DEPTH_10);
        let (codec, rc, value, depth) =
            nesprotocol::decode_encode_settings(&buf).expect("readable");
        assert_eq!(codec, nesprotocol::CODEC_KEEP);
        assert_eq!(rc, nesprotocol::RC_KEEP);
        assert_eq!(value, 0);
        assert_eq!(depth, Some(nesprotocol::DEPTH_10));
    }

    const CBR_8M: RateControl = RateControl::Cbr { kbps: 8_000 };
    const VBR_8M: RateControl = RateControl::Vbr {
        target_kbps: 8_000,
        max_kbps: 12_000,
    };

    #[test]
    fn a_bare_bitrate_change_is_taken() {
        let c = change(RateControlMode::Cbr, 2_000, None, None);
        assert_eq!(running(&c), Some(2_000));
    }

    #[test]
    fn restating_the_current_codec_and_depth_is_not_a_change() {
        // The debug overlay sends every field on every apply, so a change that
        // only moved the slider still arrives carrying a codec. Treating that as
        // a codec change would rebuild the encoder, and an IDR with it, every
        // time somebody nudged the bitrate.
        let c = change(RateControlMode::Cbr, 2_000, Some(HwCodec::H264), None);
        assert_eq!(running(&c), Some(2_000));

        // Same, with the depth restated as what is already in force.
        let c = change(
            RateControlMode::Cbr,
            2_000,
            Some(HwCodec::H264),
            Some(EncodeBitDepth::Eight),
        );
        assert_eq!(
            bitrate_only_change(
                &c,
                CBR_8M,
                Some(StreamCodec::Hw(HwCodec::H264)),
                Some(EncodeBitDepth::Eight)
            ),
            Some(2_000),
        );
    }

    #[test]
    fn a_stated_depth_against_no_override_rebuilds() {
        // Deliberately conservative. With no override in force the running depth
        // came from the input format or the environment, and this cannot tell
        // whether the stated value matches it -- so it rebuilds rather than
        // assume. The cost is one rebuild on the first manual apply; the cost of
        // assuming wrongly is a stream whose depth silently disagrees with the
        // encoder's.
        let c = change(
            RateControlMode::Cbr,
            2_000,
            None,
            Some(EncodeBitDepth::Eight),
        );
        assert_eq!(
            bitrate_only_change(&c, CBR_8M, Some(StreamCodec::Hw(HwCodec::H264)), None),
            None
        );
    }

    #[test]
    fn a_different_codec_rebuilds() {
        // A codec is the video session's profile; there is no retuning it.
        for codec in [HwCodec::H265, HwCodec::AV1] {
            let c = change(RateControlMode::Cbr, 2_000, Some(codec), None);
            assert_eq!(running(&c), None, "{codec:?}");
        }
    }

    #[test]
    fn a_different_bit_depth_rebuilds() {
        let c = change(RateControlMode::Cbr, 2_000, None, Some(EncodeBitDepth::Ten));
        assert_eq!(running(&c), None);
    }

    #[test]
    fn switching_to_constant_qp_rebuilds() {
        let c = change(RateControlMode::Cqp, 28, None, None);
        assert_eq!(running(&c), None);
    }

    #[test]
    fn coming_back_from_constant_qp_rebuilds() {
        // The session was built without a bitrate, so there is nothing to
        // retarget -- it has to become an encode that has one.
        let c = change(RateControlMode::Cbr, 2_000, None, None);
        assert_eq!(
            bitrate_only_change(
                &c,
                RateControl::Cqp { qp: 26 },
                Some(StreamCodec::Hw(HwCodec::H264)),
                None
            ),
            None,
        );
    }

    /// The one that makes launch-time VBR survive a session. A controller has
    /// no way to say VBR, so its bitrates arrive labelled CBR; taken as a mode
    /// this would rebuild the encode as CBR and drop the ceiling on the first
    /// adjustment.
    #[test]
    fn a_bitrate_under_vbr_is_a_retune_not_a_mode_change() {
        let c = change(RateControlMode::Cbr, 2_000, None, None);
        assert_eq!(
            bitrate_only_change(&c, VBR_8M, Some(StreamCodec::Hw(HwCodec::H264)), None),
            Some(2_000),
        );
    }

    /// Everything else that rebuilds still rebuilds under VBR -- the reprieve
    /// is for the rate control label alone, not for a codec or a depth.
    #[test]
    fn a_vbr_encode_rebuilds_for_the_same_reasons_any_other_does() {
        let c = change(RateControlMode::Cbr, 2_000, Some(HwCodec::AV1), None);
        assert_eq!(
            bitrate_only_change(&c, VBR_8M, Some(StreamCodec::Hw(HwCodec::H264)), None),
            None
        );

        let c = change(RateControlMode::Cqp, 28, None, None);
        assert_eq!(
            bitrate_only_change(&c, VBR_8M, Some(StreamCodec::Hw(HwCodec::H264)), None),
            None
        );
    }
}

#[cfg(test)]
mod rate_control_tests {
    use super::{DEFAULT_BITRATE_KBPS, RateControl, resolve_rate_control};

    /// Nothing in the environment: the historical behaviour, which is a
    /// bitrate at the default.
    #[test]
    fn an_empty_environment_is_the_default_bitrate() {
        assert_eq!(
            resolve_rate_control(None, None, None, None),
            RateControl::Cbr {
                kbps: DEFAULT_BITRATE_KBPS
            },
        );
    }

    /// The inference this replaced, preserved exactly: a QP and no mode is
    /// constant QP. Anyone who set only `NESCAPTURE_QP` before this existed
    /// gets what they got before.
    #[test]
    fn a_bare_qp_still_means_constant_qp() {
        assert_eq!(
            resolve_rate_control(None, Some(26), None, None),
            RateControl::Cqp { qp: 26 },
        );
    }

    /// And the mode wins over the inference, in the direction that makes the
    /// QP the ignored one -- otherwise asking for a bitrate while a stale QP
    /// sits in the environment would silently not give you one.
    #[test]
    fn an_explicit_bitrate_mode_outranks_a_qp_in_the_environment() {
        assert_eq!(
            resolve_rate_control(Some("cbr"), Some(26), Some(8_000), None),
            RateControl::Cbr { kbps: 8_000 },
        );
    }

    #[test]
    fn a_mode_is_read_without_regard_to_case_or_surrounding_space() {
        assert_eq!(
            resolve_rate_control(Some("  VbR "), None, Some(8_000), Some(12_000)),
            RateControl::Vbr {
                target_kbps: 8_000,
                max_kbps: 12_000,
            },
        );
    }

    #[test]
    fn vbr_takes_both_numbers() {
        assert_eq!(
            resolve_rate_control(Some("vbr"), None, Some(8_000), Some(12_000)),
            RateControl::Vbr {
                target_kbps: 8_000,
                max_kbps: 12_000,
            },
        );
    }

    /// A ceiling is optional, and the one it gets is headroom over the target
    /// rather than the target itself -- a VBR encode whose ceiling is its
    /// target is a CBR encode with extra steps.
    #[test]
    fn vbr_without_a_ceiling_gets_headroom_over_the_target() {
        assert_eq!(
            resolve_rate_control(Some("vbr"), None, Some(8_000), None),
            RateControl::Vbr {
                target_kbps: 8_000,
                max_kbps: 12_000,
            },
        );
    }

    /// A ceiling under the target is not a ceiling. Raised to the target
    /// rather than refused: the target is the number the operator was more
    /// specific about, and an encode that runs is worth more than one that
    /// does not.
    #[test]
    fn a_ceiling_below_the_target_is_raised_to_it() {
        assert_eq!(
            resolve_rate_control(Some("vbr"), None, Some(8_000), Some(3_000)),
            RateControl::Vbr {
                target_kbps: 8_000,
                max_kbps: 8_000,
            },
        );
    }

    /// Constant QP asked for without a QP has no quality to hold constant.
    /// Falling back to a bitrate says so; inventing a QP would encode at a
    /// quality nobody chose.
    #[test]
    fn constant_qp_without_a_qp_falls_back_to_a_bitrate() {
        assert_eq!(
            resolve_rate_control(Some("cqp"), None, Some(8_000), None),
            RateControl::Cbr { kbps: 8_000 },
        );
    }

    #[test]
    fn an_unreadable_mode_falls_back_to_the_inference() {
        assert_eq!(
            resolve_rate_control(Some("adaptive"), Some(26), None, None),
            RateControl::Cqp { qp: 26 },
        );
        assert_eq!(
            resolve_rate_control(Some(""), None, Some(8_000), None),
            RateControl::Cbr { kbps: 8_000 },
        );
    }

    /// A ceiling has nowhere to go under a mode with no ceiling. It is
    /// dropped, not quietly turned into VBR -- the mode is the operator's to
    /// pick, and one var implying another is how a config becomes unreadable.
    #[test]
    fn a_ceiling_outside_vbr_changes_nothing() {
        assert_eq!(
            resolve_rate_control(Some("cbr"), None, Some(8_000), Some(12_000)),
            RateControl::Cbr { kbps: 8_000 },
        );
        assert_eq!(
            resolve_rate_control(None, Some(26), None, Some(12_000)),
            RateControl::Cqp { qp: 26 },
        );
    }

    /// The ceiling scales off whatever target is in force, including the
    /// default one.
    #[test]
    fn vbr_with_nothing_at_all_still_has_a_target_and_a_ceiling() {
        assert_eq!(
            resolve_rate_control(Some("vbr"), None, None, None),
            RateControl::Vbr {
                target_kbps: DEFAULT_BITRATE_KBPS,
                max_kbps: DEFAULT_BITRATE_KBPS / 2 * 3,
            },
        );
    }

    /// A target large enough to overflow the headroom arithmetic is nonsense,
    /// but nonsense that wraps is worse than nonsense that saturates: a
    /// wrapped ceiling is a *small* one, which silently throttles the encode.
    #[test]
    fn an_absurd_target_saturates_rather_than_wraps() {
        let RateControl::Vbr { max_kbps, .. } =
            resolve_rate_control(Some("vbr"), None, Some(u32::MAX), None)
        else {
            panic!("asked for vbr, got something else");
        };
        assert!(max_kbps >= u32::MAX / 2);
    }

    /// Retargeting is what a congestion controller does, and it must not
    /// disturb the ceiling: the ceiling describes the path, not the target.
    #[test]
    fn retargeting_vbr_keeps_the_ceiling() {
        let rc = RateControl::Vbr {
            target_kbps: 8_000,
            max_kbps: 12_000,
        };
        assert_eq!(
            rc.retargeted(2_000),
            RateControl::Vbr {
                target_kbps: 2_000,
                max_kbps: 12_000,
            },
        );
    }

    /// There is no target inside constant QP to move, so a caller asking for
    /// one is asking for the mode that has one.
    #[test]
    fn retargeting_constant_qp_gives_a_bitrate() {
        assert_eq!(
            RateControl::Cqp { qp: 26 }.retargeted(2_000),
            RateControl::Cbr { kbps: 2_000 },
        );
    }

    #[test]
    fn only_a_bitrate_mode_reports_a_target() {
        assert_eq!(RateControl::Cbr { kbps: 8_000 }.target_kbps(), Some(8_000));
        assert_eq!(
            RateControl::Vbr {
                target_kbps: 8_000,
                max_kbps: 12_000,
            }
            .target_kbps(),
            Some(8_000),
        );
        assert_eq!(RateControl::Cqp { qp: 26 }.target_kbps(), None);
    }
}

#[cfg(test)]
mod stream_colour_tests {
    use super::{
        VK_COLOR_SPACE_HDR10_ST2084_EXT, VK_COLOR_SPACE_SRGB_NONLINEAR_KHR, stream_colour,
    };
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU32;

    fn mastered() -> nesprotocol::SurfaceColor {
        nesprotocol::SurfaceColor {
            space: nesprotocol::SURFACE_COLOR_BT2020_PQ,
            max_cll: 500,
            max_fall: 100,
            min_luminance: 1000,
            max_luminance: 5_000_000,
        }
    }

    /// The regression, seen switching Cyberpunk out of HDR. The swapchain came
    /// back plain sRGB and capture encoded sRGB, but the compositor still had
    /// the surface down as HDR -- so a client told only the compositor's view
    /// kept presenting sRGB frames through a PQ swapchain.
    #[test]
    fn leaving_hdr_is_reported_even_while_the_compositor_still_says_hdr() {
        let declared = Mutex::new(Some(mastered()));
        let resolved = AtomicU32::new(VK_COLOR_SPACE_SRGB_NONLINEAR_KHR);
        let colour = stream_colour(&declared, &resolved).unwrap();
        assert_eq!(colour.space, nesprotocol::SURFACE_COLOR_SRGB);
    }

    /// An SDR stream carries no mastering numbers. Its brightness is the
    /// display's business, and leaving HDR's attached would describe a picture
    /// that is no longer being sent.
    #[test]
    fn an_sdr_stream_carries_no_mastering_numbers() {
        let declared = Mutex::new(Some(mastered()));
        let resolved = AtomicU32::new(VK_COLOR_SPACE_SRGB_NONLINEAR_KHR);
        let colour = stream_colour(&declared, &resolved).unwrap();
        assert_eq!(colour.max_cll, 0);
        assert_eq!(colour.max_fall, 0);
        assert_eq!(colour.max_luminance, 0);
    }

    /// An HDR stream keeps them, because the compositor is the only side that
    /// has them.
    #[test]
    fn an_hdr_stream_keeps_what_the_compositor_said() {
        let declared = Mutex::new(Some(mastered()));
        let resolved = AtomicU32::new(VK_COLOR_SPACE_HDR10_ST2084_EXT);
        let colour = stream_colour(&declared, &resolved).unwrap();
        assert_eq!(colour.space, nesprotocol::SURFACE_COLOR_BT2020_PQ);
        assert_eq!(colour.max_cll, 500);
        assert_eq!(colour.max_luminance, 5_000_000);
    }

    /// An HDR stream whose compositor said nothing is still HDR. Saying so
    /// with no numbers beats not saying it.
    #[test]
    fn an_hdr_stream_with_nothing_declared_is_still_hdr() {
        let declared = Mutex::new(None);
        let resolved = AtomicU32::new(VK_COLOR_SPACE_HDR10_ST2084_EXT);
        let colour = stream_colour(&declared, &resolved).unwrap();
        assert_eq!(colour.space, nesprotocol::SURFACE_COLOR_BT2020_PQ);
    }

    /// Before the first frame there is nothing to report, and reporting SDR
    /// would make every session start by telling its clients something that
    /// may be wrong.
    #[test]
    fn nothing_is_said_before_the_first_frame() {
        let declared = Mutex::new(None);
        let resolved = AtomicU32::new(u32::MAX);
        assert!(stream_colour(&declared, &resolved).is_none());
    }
}

#[cfg(test)]
mod pyrowave_tests {
    use super::*;
    use nesprotocol::pyrowave::{CHROMA_420, CHROMA_444};

    fn request(value: u32, packet_size: Option<u16>) -> nesprotocol::EncodeSettings {
        nesprotocol::EncodeSettings {
            codec: CODEC_PYROWAVE,
            rate_control: nesprotocol::RC_CBR,
            value,
            bit_depth: Some(nesprotocol::DEPTH_8),
            chroma: Some(CHROMA_444),
            packet_size,
        }
    }

    #[test]
    fn a_request_from_the_hub_is_taken() {
        assert_eq!(
            pyro_request(&request(300_000, Some(1440)), true),
            Ok(PyroSettings {
                kbps: 300_000,
                chroma: CHROMA_444,
                packet_size: 1440,
            })
        );
    }

    /// The hub fills in the rate and the packet size. A request without them
    /// did not come through one, and encoding it at a guessed size would
    /// produce packets the path may not carry.
    #[test]
    fn a_request_the_hub_did_not_complete_is_refused() {
        assert!(pyro_request(&request(0, Some(1440)), true).is_err());
        assert!(pyro_request(&request(300_000, None), true).is_err());
        assert!(pyro_request(&request(300_000, Some(63)), true).is_err());
        let mut cqp = request(300_000, Some(1440));
        cqp.rate_control = nesprotocol::RC_CQP;
        assert!(pyro_request(&cqp, true).is_err());
        let mut odd = request(300_000, Some(1440));
        odd.chroma = Some(7);
        assert!(pyro_request(&odd, true).is_err());
    }

    /// The fallback device has no nespyro context: PyroWave runs on the
    /// game's device or not at all.
    #[test]
    fn no_pyrowave_on_a_device_of_its_own() {
        assert!(pyro_request(&request(300_000, Some(1440)), false).is_err());
    }

    #[test]
    fn a_missing_chroma_means_420() {
        let mut r = request(300_000, Some(1440));
        r.chroma = None;
        assert_eq!(pyro_request(&r, true).unwrap().chroma, CHROMA_420);
    }

    #[test]
    fn caps_name_pyrowave_only_where_it_runs() {
        let caps = host_caps(None, true);
        assert!(caps.supports(CODEC_PYROWAVE, nesprotocol::DEPTH_8));
        assert!(caps.supports(CODEC_PYROWAVE, nesprotocol::DEPTH_10));
        assert!(!host_caps(None, false).supports_codec(CODEC_PYROWAVE));
        // And negotiation still never lands on it.
        assert_eq!(caps.best(caps), None);
    }

    fn key(colorspace: u32, input_fmt: InputFormat) -> PyroKey {
        PyroKey {
            width: 1920,
            height: 1080,
            input_fmt,
            colorspace,
            ten_bit: false,
            chroma: CHROMA_420,
            packet_size: 1188,
        }
    }

    #[test]
    fn an_sdr_surface_is_bt709_at_eight_bits() {
        let c = pyro_config(
            key(VK_COLOR_SPACE_SRGB_NONLINEAR_KHR, InputFormat::BGRA),
            200_000,
            60,
        )
        .unwrap();
        assert_eq!(c.colour, nespyro::ColourDescription::bt709());
        assert_eq!(c.source, nespyro::Source::Srgb);
        assert_eq!(c.depth, nespyro::Depth::Eight);
        assert_eq!(c.chroma, nespyro::Chroma::Yuv420);
        assert_eq!(c.target_bitrate, 200_000_000);
        assert_eq!(c.packet_size, 1188);
    }

    #[test]
    fn ten_bits_asked_for_sdr_is_sixteen_bit_planes() {
        let mut k = key(VK_COLOR_SPACE_SRGB_NONLINEAR_KHR, InputFormat::BGRA);
        k.ten_bit = true;
        assert_eq!(
            pyro_config(k, 1, 60).unwrap().depth,
            nespyro::Depth::Sixteen
        );
    }

    #[test]
    fn hdr10_is_carried_as_it_is() {
        let c = pyro_config(
            key(VK_COLOR_SPACE_HDR10_ST2084_EXT, InputFormat::ABGR2101010),
            1,
            60,
        )
        .unwrap();
        assert_eq!(c.colour, nespyro::ColourDescription::bt2020_pq());
        assert_eq!(c.source, nespyro::Source::Bt2020Pq);
        assert_eq!(c.depth, nespyro::Depth::Sixteen, "HDR at eight bits bands");
    }

    /// The same rule the hardware path follows, through the same function: a
    /// float surface declared PQ is scRGB, not PQ.
    #[test]
    fn a_float_surface_is_scrgb_whatever_it_declares() {
        let c = pyro_config(
            key(VK_COLOR_SPACE_HDR10_ST2084_EXT, InputFormat::RGBA16F),
            1,
            60,
        )
        .unwrap();
        assert_eq!(c.source, nespyro::Source::Bt709Linear);
        assert_eq!(c.colour, nespyro::ColourDescription::bt2020_pq());
        // scRGB's white is 80 nits. At the 203 other linear sources use,
        // Cyberpunk's scRGB mode came out far too bright on PyroWave alone.
        assert_eq!(c.reference_white_nits, Some(80.0));
    }

    #[test]
    fn a_444_request_is_444() {
        let mut k = key(VK_COLOR_SPACE_SRGB_NONLINEAR_KHR, InputFormat::BGRA);
        k.chroma = CHROMA_444;
        assert_eq!(
            pyro_config(k, 1, 60).unwrap().chroma,
            nespyro::Chroma::Yuv444
        );
    }

    fn settings() -> PyroSettings {
        PyroSettings {
            kbps: 300_000,
            chroma: CHROMA_420,
            packet_size: 1188,
        }
    }

    fn pyro_change(kbps: u32, pyro: Option<PyroSettings>) -> EncodeSettingsChange {
        EncodeSettingsChange {
            codec: Some(StreamCodec::PyroWave),
            rate_control_mode: Some(RateControlMode::Cbr),
            value: kbps,
            bit_depth: None,
            pyro,
        }
    }

    #[test]
    fn a_new_pyrowave_rate_is_not_a_rebuild() {
        let to = PyroSettings {
            kbps: 150_000,
            ..settings()
        };
        assert_eq!(
            pyro_bitrate_only(&pyro_change(150_000, Some(to)), Some(settings()), None),
            Some(150_000)
        );
    }

    /// A packet size or a chroma format is the shape of the stream, and only
    /// a new encoder makes that.
    #[test]
    fn a_new_packet_size_or_chroma_is_a_rebuild() {
        let bigger = PyroSettings {
            packet_size: 1400,
            ..settings()
        };
        assert_eq!(
            pyro_bitrate_only(&pyro_change(300_000, Some(bigger)), Some(settings()), None),
            None
        );
        let full = PyroSettings {
            chroma: CHROMA_444,
            ..settings()
        };
        assert_eq!(
            pyro_bitrate_only(&pyro_change(300_000, Some(full)), Some(settings()), None),
            None
        );
    }

    #[test]
    fn a_switch_away_is_not_a_rate_change() {
        let mut c = pyro_change(8_000, None);
        c.codec = Some(StreamCodec::Hw(HwCodec::AV1));
        assert_eq!(pyro_bitrate_only(&c, Some(settings()), None), None);
        // And there is nothing to retune before PyroWave has run at all.
        assert_eq!(pyro_bitrate_only(&pyro_change(1, None), None, None), None);
    }

    #[test]
    fn a_different_pyrowave_request_is_never_nothing() {
        let other = PyroSettings {
            packet_size: 1400,
            ..settings()
        };
        let mut c = pyro_change(300_000, Some(other));
        c.rate_control_mode = None;
        assert!(!changes_nothing(
            &c,
            Some(StreamCodec::PyroWave),
            None,
            Some(settings())
        ));
        c.pyro = Some(settings());
        assert!(changes_nothing(
            &c,
            Some(StreamCodec::PyroWave),
            None,
            Some(settings())
        ));
    }

    /// What the encoder hands over is what the hub puts back together:
    /// every packet, in order, the critical count and the frame's own size.
    #[test]
    fn a_pyrowave_frame_reaches_the_hub_whole() {
        let mut data = Vec::new();
        let mut packets = Vec::new();
        for i in 0..3000usize {
            let start = data.len();
            data.extend((0..1100).map(|k| (i + k) as u8));
            packets.push(start..data.len());
        }
        let frame = nespyro::EncodedFrame {
            data,
            packets,
            critical_packets: 4,
            index: 41,
            sequence: 1,
            stats: Default::default(),
        };
        let messages = pyro_messages(&frame, 1234, 2560, 1440).expect("chunks");
        assert!(messages.len() > 1, "a 3 MB frame in one message");

        let mut asm = nesprotocol::pyrowave::FrameAssembler::new();
        let mut got = None;
        for m in &messages {
            let ipc = nesprotocol::decode_ipc_frame(m).expect("an IPC frame");
            got = asm.push(&ipc, 0).expect("assembles").or(got);
        }
        let got = got.expect("the hub completed the frame");
        assert_eq!(got.frame, 41);
        assert_eq!(got.critical, 4);
        assert_eq!(
            (got.meta.ts_ms, got.meta.width, got.meta.height),
            (1234, 2560, 1440)
        );
        assert_eq!(got.packets.len(), frame.packets.len());
        for (i, r) in frame.packets.iter().enumerate() {
            assert_eq!(got.packet(i), &frame.data[r.clone()], "packet {i}");
        }
    }

    /// A slot held by a frame the encoder has not finished with.
    struct Fake {
        done: std::rc::Rc<std::cell::Cell<bool>>,
        released: std::rc::Rc<std::cell::RefCell<Vec<u32>>>,
        id: u32,
    }

    impl Hold for Fake {
        fn done(&self) -> bool {
            self.done.get()
        }
        fn release(self) {
            self.released.borrow_mut().push(self.id);
        }
    }

    /// Two PyroWave frames in flight hold two slots, and each goes back when
    /// its own frame is done -- never sooner, which is the blit racing a read.
    #[test]
    fn held_slots_go_back_in_order_once_done() {
        let released = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let flags: Vec<_> = (0..2)
            .map(|_| std::rc::Rc::new(std::cell::Cell::new(false)))
            .collect();
        let mut held: std::collections::VecDeque<Fake> = (0..2)
            .map(|i| Fake {
                done: flags[i].clone(),
                released: released.clone(),
                id: i as u32,
            })
            .collect();

        release_done(&mut held);
        assert!(
            released.borrow().is_empty(),
            "a slot went back while in use"
        );

        flags[0].set(true);
        release_done(&mut held);
        assert_eq!(*released.borrow(), [0]);
        assert_eq!(held.len(), 1);

        flags[1].set(true);
        release_done(&mut held);
        assert_eq!(*released.borrow(), [0, 1]);
        assert!(held.is_empty());
    }

    /// A later point on one timeline is never reached before an earlier one,
    /// so a done slot behind one still in use waits with it.
    #[test]
    fn a_done_slot_behind_a_busy_one_waits() {
        let released = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let busy = std::rc::Rc::new(std::cell::Cell::new(false));
        let done = std::rc::Rc::new(std::cell::Cell::new(true));
        let mut held = std::collections::VecDeque::from([
            Fake {
                done: busy,
                released: released.clone(),
                id: 0,
            },
            Fake {
                done,
                released: released.clone(),
                id: 1,
            },
        ]);
        release_done(&mut held);
        assert!(released.borrow().is_empty());
    }
}

/// The registry picture is the encoder's own arguments, in the wire's terms.
#[cfg(test)]
mod announced_layer_format_tests {
    use super::*;

    #[test]
    fn the_announced_format_is_the_encoders_own_picture() {
        assert_eq!(
            announced_format(
                Codec::H265,
                1280,
                720,
                30,
                EncodeBitDepth::Ten,
                PixelFormat::Yuv444,
            ),
            Ok(LayerFormat {
                codec_id: nesprotocol::v4::codec::CODEC_ID_H265,
                width: 1280,
                height: 720,
                fps: 30,
                bit_depth: 10,
                chroma: nesprotocol::pyrowave::CHROMA_444,
            })
        );

        assert_eq!(
            announced_format(
                Codec::H264,
                1920,
                1080,
                60,
                EncodeBitDepth::Eight,
                PixelFormat::Yuv420,
            )
            .map(|format| (format.codec_id, format.bit_depth, format.chroma)),
            Ok((nesprotocol::v4::codec::CODEC_ID_H264, 8, 0))
        );
    }

    /// A value this build cannot name is not announced at all: 4:2:2 has no
    /// chroma id and a frame rate past `u16` has no wire form.
    #[test]
    fn an_unnameable_picture_is_not_announced() {
        assert_eq!(chroma_id(PixelFormat::Yuv422), None);
        assert!(
            announced_format(
                Codec::H264,
                1920,
                1080,
                60,
                EncodeBitDepth::Eight,
                PixelFormat::Yuv422,
            )
            .is_err(),
            "4:2:2 has no chroma id"
        );
        assert!(
            announced_format(
                Codec::H264,
                1920,
                1080,
                u32::from(u16::MAX) + 1,
                EncodeBitDepth::Eight,
                PixelFormat::Yuv420,
            )
            .is_err(),
            "a frame rate past u16 has no wire form"
        );
    }

    /// PyroWave's picture comes from the key its encoder was built with, not
    /// from a profile: the full extent, the requested depth and that chroma.
    #[test]
    fn the_pyro_format_is_the_encoders_key() {
        let key = PyroKey {
            width: 2560,
            height: 1440,
            input_fmt: InputFormat::BGRA,
            colorspace: VK_COLOR_SPACE_SRGB_NONLINEAR_KHR,
            ten_bit: true,
            chroma: nesprotocol::pyrowave::CHROMA_420,
            packet_size: 1_400,
        };
        assert_eq!(
            pyro_layer_format(&key, 30),
            Ok(LayerFormat {
                codec_id: nesprotocol::v4::codec::CODEC_ID_PYROWAVE,
                width: 2560,
                height: 1440,
                fps: 30,
                bit_depth: 10,
                chroma: nesprotocol::pyrowave::CHROMA_420,
            })
        );
        assert!(
            pyro_layer_format(&key, u32::from(u16::MAX) + 1).is_err(),
            "a frame rate past u16 is not announced"
        );
    }
}
