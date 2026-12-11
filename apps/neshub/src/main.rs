mod control;
mod dgram;
#[cfg(test)]
mod e2e_tests;
mod ipc_listener;
mod keyframe;
mod negotiation;
mod pyro;
mod screenshot;
mod session;
mod ticket;
mod v4;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use iroh::endpoint::presets;

use crate::session::SessionManager;
use crate::ticket::NestriTicket;
use crate::v4::ALPN_V4;
use crate::v4::audio_ipc::{AUDIO_EVENT_QUEUE, AudioEvent, AudioIpcReader};
use crate::v4::capture::SYNTHETIC_WINDOW;
use crate::v4::capture_loop::{CaptureAttribution, CaptureLoop, DatagramCommands};
use crate::v4::compositor_import::CompositorImporter;
use crate::v4::encoded::{CaptureCommands, CaptureFormat, PreEncodedFactory};
use crate::v4::frame_store::CompositorFrameStore;
use crate::v4::host::{V4Event, V4Host, V4HostConfig, V4Server};
use crate::v4::hybrid_factory::{HybridFactory, SourceMap};
use crate::v4::pixelforge_encoder::PixelforgeFactory;
use crate::v4::window_ipc::{WindowIpcServer, window_ipc_loop};
use nesprotocol::v4::codec::CODEC_ID_H264;
use nesprotocol::{ALPNS, Carrier};
use nessession::EncodeError;

#[derive(Parser, Debug)]
#[command(name = "neshub")]
struct Args {
    /// Relay mode: default, none, or a custom relay URL
    #[arg(long, env = "NESTRI_RELAY", default_value = "default")]
    relay: String,

    /// Serve the v4 layer-capture host on one v4 ALPN instead of the v2 stack.
    ///
    /// Plan 2A: one synthetic window, one client, one connection. The v2 path
    /// is untouched when this is absent.
    #[arg(long)]
    v4: bool,

    /// Use the Plan 2A implicit-layer capture instead of the compositor catalog.
    ///
    /// Only meaningful with `--v4`. Kept for the 2A loopback and for a host
    /// whose compositor cannot supply buffers; the default is the compositor
    /// catalog, which is the path Plan 2B is built on.
    #[arg(long)]
    layer_capture: bool,

    /// The most pixelforge encoders the compositor path may hold at once.
    ///
    /// One encoder per `(client, window, codec, profile)` session. Past this
    /// cap a subscription is refused with `ENCODER_BUDGET_EXHAUSTED` instead of
    /// being attached to another client's encoder. Zero is refused at startup:
    /// it would make every subscription fail.
    #[arg(long, env = "NESTRI_MAX_ENCODERS", default_value_t = DEFAULT_MAX_ENCODERS)]
    max_encoders: usize,

    /// Path for the video IPC socket (nescapture → neshub).
    ///
    /// An explicit flag (or `NESTRI_VIDEO_IPC`) wins. When neither is given,
    /// `--v4` falls back to `NESCAPTURE_IPC_PATH` — the path the layer itself
    /// dials — and then to `/tmp/nestri-video.sock`. The help says so because
    /// the default is resolved after parsing, not filled in by clap.
    #[arg(long, env = "NESTRI_VIDEO_IPC")]
    video_ipc: Option<PathBuf>,

    /// Path for the audio IPC socket (neswire → neshub)
    #[arg(
        long,
        env = "NESTRI_AUDIO_IPC",
        default_value = "/tmp/nestri-audio.sock"
    )]
    audio_ipc: PathBuf,

    /// Path for the input IPC socket (neshub → nescope).
    #[arg(
        long,
        env = "NESTRI_INPUT_IPC",
        default_value = "/tmp/nestri-input.sock"
    )]
    input_ipc: PathBuf,

    /// Path for the stats IPC socket (nescapture → neshub stats).
    #[arg(
        long,
        env = "NESTRI_STATS_IPC",
        default_value = "/tmp/nestri-stats.sock"
    )]
    stats_ipc: PathBuf,

    /// Socket the ticket is served on. neshub listens; nesinit dials and
    /// carries the ticket to the host, because the person who needs it is
    /// outside this VM and stdout here is a log file inside one.
    #[arg(
        long,
        env = "NESTRI_TICKET_IPC",
        default_value = "/tmp/nestri-ticket.sock"
    )]
    ticket_ipc: PathBuf,

    /// Audio channels (from neswire config): 2 = stereo, 6 = 5.1, 8 = 7.1
    #[arg(long, env = "NESTRI_AUDIO_CHANNELS", default_value_t = 2)]
    audio_channels: u32,

    /// Audio bitrate per channel in kbps
    #[arg(long, env = "NESTRI_AUDIO_BITRATE", default_value_t = 64)]
    audio_bitrate_per_channel: u32,

    /// Ceiling on the video bitrate, in kbps.
    ///
    /// Set by `nesinit` from the boot descriptor's video limits, which come
    /// from the tier the box was sized for. Absent means nobody said -- which is
    /// not a licence to send whatever the encoder defaults to, since that is
    /// precisely how every session came to offer 10 Mbps regardless of what the
    /// path could carry. Unset is reported, and a conservative ceiling is used.
    #[arg(
        long = "max-bitrate",
        alias = "max-bitrate-kbps",
        env = "NESTRI_MAX_BITRATE"
    )]
    max_bitrate_kbps: Option<u32>,

    /// The PyroWave rate, in kbps, for a client that asks for PyroWave without
    /// naming one.
    ///
    /// PyroWave is the LAN codec and runs at a set rate, outside the bitrate
    /// controller and above the ceiling: it is only ever used because a client
    /// asked for it.
    #[arg(long, env = "NESTRI_PYROWAVE_KBPS", default_value_t = 300_000)]
    pyrowave_kbps: u32,

    /// Path for the gamepad IPC socket (neshub ↔ nesgamepad). neshub
    /// listens; the gamepad service dials in.
    #[arg(
        long,
        env = "NESTRI_GAMEPAD_IPC",
        default_value = "/tmp/nestri-gamepad.sock"
    )]
    gamepad_ipc: PathBuf,

    /// Path for the compositor window IPC (nescope → neshub). neshub listens;
    /// the compositor dials out and publishes its catalog here. Defaults to
    /// `$XDG_RUNTIME_DIR/nestri-window.sock`; `/tmp` only when that is unset.
    #[arg(long, env = "NESTRI_WINDOW_IPC")]
    window_ipc: Option<PathBuf>,

    /// Socket nescope sends screenshots on. neshub listens; nescope dials out.
    #[arg(
        long,
        env = "NESTRI_SCREENSHOT_IPC",
        default_value = "/tmp/nestri-screenshot.sock"
    )]
    screenshot_ipc: PathBuf,
}

/// What to assume when nobody said.
///
/// Deliberately modest. A ceiling that was never set should not behave like an
/// unlimited one: the whole failure this exists to fix was a session offering
/// 10 Mbps into a path carrying under three, because no number had ever been
/// chosen and the encoder's own default stood in for one.
const DEFAULT_MAX_BITRATE_KBPS: u32 = 4_000;

/// The video socket when neither the hub nor the layer was configured.
const DEFAULT_VIDEO_IPC: &str = "/tmp/nestri-video.sock";

/// The compositor window IPC socket when nothing named one.
///
/// `$XDG_RUNTIME_DIR` is the per-user, per-login location a socket belongs in;
/// `/tmp` is only for a process without one. Both nescope and neshub use this
/// rule, so their defaults agree without either having to be told the path.
fn default_window_socket() -> PathBuf {
    window_socket_in(std::env::var_os("XDG_RUNTIME_DIR"))
}

/// [`default_window_socket`] with the environment injected, for the test.
fn window_socket_in(runtime_dir: Option<std::ffi::OsString>) -> PathBuf {
    match runtime_dir {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("nestri-window.sock"),
        _ => PathBuf::from("/tmp/nestri-window.sock"),
    }
}

/// How many pixelforge encoders a host holds with nobody's setting.
///
/// One per session: a 1080p H.264 encode session costs a device context, its
/// DPB and its bitstream buffers, and 2B1 serves one client. Eight leaves room
/// for a handful of windows without letting a pathological sequence of
/// subscriptions exhaust the GPU.
const DEFAULT_MAX_ENCODERS: usize = 8;

/// The configured encoder budget, or why it cannot be used.
///
/// Zero is not a budget, it is a stream that can never start: every
/// subscription would be refused with `ENCODER_BUDGET_EXHAUSTED` and the
/// refusal named a limit the operator asked for. Refused here, where the
/// setting can be named, rather than at the first client.
fn resolve_max_encoders(configured: usize) -> Result<usize> {
    if configured == 0 {
        anyhow::bail!(
            "--max-encoders 0 would refuse every subscription; name at least one encoder"
        );
    }
    Ok(configured)
}

/// The video bitrate ceiling placed on every compositor encoder.
///
/// Zero is not a ceiling, it is a stream that can never start: `PixelforgeFactory`
/// refuses any profile whose negotiated rate is above it, so every subscription
/// would fail with a limit the operator asked for. Refused here, where the
/// setting is still a name in an argument.
///
/// Absent is reported and answered with the conservative default: nobody naming
/// a ceiling is not a licence for the encoder's own default, which is how every
/// session came to offer 10 Mbps regardless of the path.
fn resolve_max_bitrate(configured: Option<u32>) -> Result<u32> {
    match configured {
        Some(0) => anyhow::bail!(
            "--max-bitrate 0 would refuse every subscription; name a positive ceiling in kbit/s"
        ),
        Some(kbps) => Ok(kbps),
        None => {
            tracing::warn!(
                ceiling_kbps = DEFAULT_MAX_BITRATE_KBPS,
                "no video ceiling was configured; using the conservative default"
            );
            Ok(DEFAULT_MAX_BITRATE_KBPS)
        }
    }
}

/// Precedence for the socket `--v4` binds: the hub's setting, then the layer's
/// own `NESCAPTURE_IPC_PATH`, then the tagged default.
///
/// A person or supervisor that named a path means it, so it outranks the
/// layer's environment. The layer's setting still beats the default, because
/// `nescapture` dials it: binding anything else sends every frame to a socket
/// nobody reads. Split out as a free function so the order can be tested
/// without writing process-wide environment variables from a parallel test.
fn resolve_v4_video_ipc(
    configured: Option<PathBuf>,
    layer_setting: Option<PathBuf>,
) -> (PathBuf, &'static str) {
    match (configured, layer_setting) {
        (Some(path), _) => (path, "--video-ipc/NESTRI_VIDEO_IPC"),
        (None, Some(path)) => (path, "NESCAPTURE_IPC_PATH"),
        (None, None) => (PathBuf::from(DEFAULT_VIDEO_IPC), "default"),
    }
}

impl Args {
    /// The v2 stack's video socket: the hub's own setting, or the default.
    ///
    /// The v2 path never consulted the layer's environment and still does not;
    /// only `--v4` resolves a fallback, where the layer's own setting is the
    /// one that decides whether frames arrive at all.
    fn video_ipc(&self) -> PathBuf {
        self.video_ipc
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_VIDEO_IPC))
    }

    /// The socket `--v4` binds, and which setting chose it.
    ///
    /// Warns when both settings are present and disagree: the hub silently
    /// binding one path while the layer dials another is a stream that never
    /// shows a picture, and the log is the only place that becomes visible.
    fn v4_video_ipc(&self) -> (PathBuf, &'static str) {
        let layer_setting = std::env::var_os("NESCAPTURE_IPC_PATH").map(PathBuf::from);
        if let (Some(hub), Some(layer)) = (&self.video_ipc, &layer_setting)
            && hub != layer
        {
            tracing::warn!(
                hub = %hub.display(),
                layer = %layer.display(),
                "the hub's video socket and NESCAPTURE_IPC_PATH disagree; the hub binds \
                 its own path, so the layer must be pointed at it or every frame goes to \
                 a socket nobody reads"
            );
        }
        resolve_v4_video_ipc(self.video_ipc.clone(), layer_setting)
    }
}

/// What a PyroWave packet is sized to with no client to measure: a datagram
/// at QUIC's minimum MTU always carries this much.
const FALLBACK_PYRO_PACKET_BYTES: usize = 1100;

/// Name the PyroWave packet size in an encode command bound for nescapture.
///
/// Filled in here, as the command leaves, because what fits a datagram is a
/// fact about the path *now*. Any other command passes untouched.
fn fill_pyrowave_packet_size(cmd: &mut Vec<u8>, limit: Option<usize>) {
    if cmd.first() != Some(&nesprotocol::MSG_ENCODE_SETTINGS) {
        return;
    }
    let Some(mut settings) = nesprotocol::decode_encode_settings_ext(&cmd[1..]) else {
        return;
    };
    if settings.codec != nesprotocol::CODEC_PYROWAVE {
        return;
    }
    let size = limit
        .unwrap_or(FALLBACK_PYRO_PACKET_BYTES)
        .min(usize::from(u16::MAX));
    settings.packet_size = Some(size as u16);
    // Every field before it has to be present for it to be read.
    settings.bit_depth.get_or_insert(nesprotocol::DEPTH_8);
    settings
        .chroma
        .get_or_insert(nesprotocol::pyrowave::CHROMA_420);
    cmd.truncate(1);
    nesprotocol::encode_settings(cmd, &settings);
    tracing::info!(
        "PyroWave at {} kbps, packets of {size} bytes",
        settings.value
    );
}

/// Apply `--relay` to an endpoint builder.
///
/// Shared by the v2 and v4 entry points so the two cannot disagree about what
/// "none" or a custom relay means. The relay is transport policy, not wire
/// policy: both stacks want the same answer.
fn apply_relay(
    mut builder: iroh::endpoint::Builder,
    relay: &str,
) -> Result<iroh::endpoint::Builder> {
    match relay {
        "default" | "" => {
            builder = builder.relay_mode(iroh::endpoint::RelayMode::Default);
            tracing::info!("using default n0-computer relays");
        }
        "none" | "off" | "disabled" => {
            builder = builder.relay_mode(iroh::endpoint::RelayMode::Disabled);
            tracing::info!("relays disabled (direct connections only)");
        }
        url => {
            let relay_url: iroh::RelayUrl = url.parse()?;
            let relay_map = iroh::RelayMap::empty();
            relay_map.insert(
                relay_url.clone(),
                Arc::new(iroh::RelayConfig::new(relay_url, None)),
            );
            builder = builder.relay_mode(iroh::endpoint::RelayMode::Custom(relay_map));
            tracing::info!("using custom relay: {url}");
        }
    }
    Ok(builder)
}

/// Serve the v4 host on one ALPN.
///
/// The v2 stack is not started: the two modes share the endpoint type and
/// nothing else, and running both listeners on one process would make "which
/// client is this" ambiguous.
///
/// The default is the compositor catalog host — real windows, imported buffers,
/// one encoder per session — because that is the path Plan 2B is built on.
/// `--layer-capture` keeps the Plan 2A implicit-layer host for a host whose
/// compositor cannot supply buffers and for the 2A loopback tests.
async fn run_v4(args: Args) -> Result<()> {
    // Checked before anything is bound: a zero budget and a zero ceiling are
    // configurations that can never serve a subscription.
    let max_encoders = resolve_max_encoders(args.max_encoders)?;
    let max_bitrate_kbps = resolve_max_bitrate(args.max_bitrate_kbps)?;
    tracing::info!(
        max_encoders,
        ceiling_kbps = max_bitrate_kbps,
        "compositor encoder budget: one pixelforge encoder per client session"
    );

    if args.layer_capture {
        tracing::warn!(
            "--layer-capture: serving the Plan 2A synthetic window, not the compositor catalog"
        );
        return run_v4_layer(args, max_encoders).await;
    }
    run_v4_compositor(args, max_encoders, max_bitrate_kbps).await
}

/// The layer command sink used when its socket cannot be opened.
///
/// The compositor catalog is still served, and so is the layer branch: a
/// session on a layer window streams the layer's own pre-encoded bytes. What it
/// cannot do is *ask* the layer to change anything.
///
/// Reporting that as a delivery failure is the wrong answer.
/// `HostSession::on_subscribe` reads a failed keyframe request as an encoder
/// refusal and answers `ENCODER_REFUSED`, so every layer subscription on this
/// host would be refused; a failed bitrate request retires the live session.
/// Neither is true: the encoder exists, it just cannot be addressed. So the
/// fallback accepts the request and records it once. The session stays
/// `awaiting_keyframe` until the layer emits its next natural IDR, and its
/// bitrate stays whatever the layer was already using — a visible line in the
/// log, not a dead stream.
struct UnavailableLayerCommands {
    /// What went wrong when the socket was opened, for the one log line.
    reason: String,
    /// Whether that line has been written. Every later request logs at debug:
    /// a client may ask for a keyframe or a target repeatedly, and this is a
    /// startup failure that has already been reported.
    reported: std::sync::atomic::AtomicBool,
}

impl UnavailableLayerCommands {
    /// A sink that records `reason` once instead of delivering anything.
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            reported: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Accept one request the layer will not hear.
    ///
    /// `Ok` on purpose: see the type's documentation. The request is recorded,
    /// never claimed to have been delivered.
    fn accept(&self, request: &str) -> Result<(), EncodeError> {
        if !self
            .reported
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            tracing::warn!(
                request,
                reason = %self.reason,
                "the layer cannot be asked to change its encoder: this session keeps the layer's \
                 current stream and starts on its next natural keyframe"
            );
        } else {
            tracing::debug!(
                request,
                reason = %self.reason,
                "dropped a layer command: the command socket is unavailable"
            );
        }
        Ok(())
    }
}

impl CaptureCommands for UnavailableLayerCommands {
    fn request_keyframe(&self) -> Result<(), EncodeError> {
        self.accept("keyframe")
    }

    fn set_bitrate_kbps(&self, kbps: u32) -> Result<(), EncodeError> {
        self.accept(&format!("bitrate {kbps} kbit/s"))
    }
}

#[cfg(test)]
mod layer_sink_tests {
    use super::UnavailableLayerCommands;
    use crate::v4::encoded::{CaptureCommands, CaptureFormat, PreEncodedFactory};

    use nesprotocol::v4::codec::CODEC_ID_H264;
    use nesprotocol::v4::control::{
        AUDIO_LAYOUT_STEREO, CaptureSources, ClientProfile, ControlMessage, WindowInfo, WindowRole,
    };
    use nesprotocol::v4::ids::{ClientId, WIRE_VERSION, WindowId};
    use nessession::{HostInput, HostOutput, HostSession};

    const WINDOW: WindowId = 7;
    const CLIENT: ClientId = 1;

    fn profile() -> ClientProfile {
        ClientProfile {
            codec_id: CODEC_ID_H264,
            bit_depth: 8,
            chroma: 0,
            width: 1920,
            height: 1080,
            fps: 60,
            initial_bitrate_kbps: 8_000,
            audio_layouts: AUDIO_LAYOUT_STEREO,
        }
    }

    fn format() -> CaptureFormat {
        CaptureFormat {
            width: 1920,
            height: 1080,
            fps: 60,
            bit_depth: 8,
            chroma: 0,
        }
    }

    fn window_info() -> WindowInfo {
        WindowInfo {
            id: WINDOW,
            title: "layer window".to_owned(),
            app_id: None,
            role: WindowRole::Regular,
            width: 1920,
            height: 1080,
            focused: false,
            fullscreen: false,
            primary: false,
            sources: CaptureSources::LAYER,
            has_overlays: false,
        }
    }

    fn host_with_fallback() -> HostSession {
        let sink = UnavailableLayerCommands::new("the layer command socket could not be opened");
        let factory = PreEncodedFactory::new(WINDOW, CODEC_ID_H264, format(), sink);
        let mut host = HostSession::new(factory);
        host.window_opened(window_info());
        host.handle(HostInput::Control {
            client: CLIENT,
            message: ControlMessage::Hello {
                version: WIRE_VERSION,
                features: 0,
                profile: profile(),
            },
        });
        host
    }

    fn assigned(outputs: &[HostOutput]) -> bool {
        outputs.iter().any(|output| {
            matches!(
                output,
                HostOutput::Control {
                    message: ControlMessage::StreamAssigned { window, .. },
                    ..
                } if *window == WINDOW
            )
        })
    }

    /// A failed keyframe request is read as an encoder refusal, so an
    /// unavailable command socket must not fail it: every layer subscription on
    /// that host would be refused, and a bitrate change would retire the live
    /// session. The fallback accepts and records the request instead; the
    /// session stays `awaiting_keyframe` until the layer's next natural IDR.
    #[test]
    fn a_layer_subscription_is_served_without_a_command_socket() {
        let mut host = host_with_fallback();

        let outputs = host.handle(HostInput::Control {
            client: CLIENT,
            message: ControlMessage::Subscribe {
                window: WINDOW,
                profile: profile(),
            },
        });
        assert!(
            assigned(&outputs),
            "the layer subscription is assigned, not refused: {outputs:?}"
        );
        assert_eq!(host.session_count(), 1);

        let outputs = host.handle(HostInput::Control {
            client: CLIENT,
            message: ControlMessage::BitrateUpdate {
                window: WINDOW,
                bitrate_kbps: 4_000,
            },
        });
        assert!(
            outputs.is_empty(),
            "a bitrate target the layer will not hear is not an error: {outputs:?}"
        );
        assert_eq!(
            host.session_count(),
            1,
            "a bitrate change must not retire a live layer session"
        );
    }

    /// The sink's own contract: it reports nothing as a delivery failure.
    #[test]
    fn the_fallback_sink_accepts_what_it_cannot_deliver() {
        let sink = UnavailableLayerCommands::new("the layer command socket could not be opened");
        assert!(sink.request_keyframe().is_ok());
        assert!(sink.set_bitrate_kbps(4_000).is_ok());
    }
}

/// Serve the compositor catalog: nescope's windows, imported buffers, and one
/// pixelforge encoder per client session.
///
/// One `VideoContext` is the process's only one: the importer turns a
/// committed DMA-BUF into an image on it, and the factory makes every encoder
/// from it. That is what keeps the handoff a `vk::Image` instead of a copy.
///
/// The encoder factory is the hybrid one: the pixelforge pool for a window the
/// compositor supplies, a pre-encoded adapter for a window whose layer carries
/// the pixels. The layer branch starts empty because a layer window's codec and
/// picture arrive with the compositor's `LayerStream`; `HostSession` registers
/// them from there.
async fn run_v4_compositor(args: Args, max_encoders: usize, max_bitrate_kbps: u32) -> Result<()> {
    // H.264 in the reference configuration. A profile naming another codec is
    // refused by the factory rather than attached to a stream this host cannot
    // produce.
    let codec_id = CODEC_ID_H264;
    let context = pixelforge::VideoContextBuilder::new()
        .app_name("neshub-v4-compositor")
        .require_encode(pixelforge::Codec::H264)
        .build()
        .context("create the pixelforge Vulkan context for compositor capture")?;

    let store: Arc<CompositorFrameStore> = Arc::new(CompositorFrameStore::new());
    let compositor = PixelforgeFactory::new(context.clone(), Arc::clone(&store), max_encoders)
        .with_bitrate_ceiling_kbps(max_bitrate_kbps);
    let importer = CompositorImporter::new(context);
    // The layer branch's command sink. `DatagramCommands` is the layer's one
    // way to learn about a keyframe or bitrate request, and it is a fallible
    // constructor; a failure is reported and the compositor catalog still
    // starts.
    let layer = match DatagramCommands::new(DatagramCommands::DEFAULT_PATH) {
        Ok(commands) => PreEncodedFactory::empty(commands),
        Err(error) => {
            tracing::warn!(
                path = DatagramCommands::DEFAULT_PATH,
                "could not open the layer command socket: the layer branch still streams, but \
                 its keyframe and bitrate requests will be recorded and dropped. The compositor \
                 catalog is still served: {error}"
            );
            PreEncodedFactory::empty(UnavailableLayerCommands::new(format!(
                "the layer command socket at {} could not be opened: {error}",
                DatagramCommands::DEFAULT_PATH
            )))
        }
    };
    // The source map the factory reads and the host writes. One `Arc` for both
    // sides is what makes a catalog change or a layer binding reach the next
    // subscription, and it is what routes a layer frame to the right window.
    let sources = Arc::new(SourceMap::new());
    let factory = HybridFactory::new(compositor, layer, Arc::clone(&sources));
    // The input IPC is the v4 path's only keyboard and pointer route: a leased
    // event is published as one targeted frame and nescope dials this socket
    // to receive it. The same listener also reads cursor and stats replies from
    // nescope; nothing on the v4 compositor path consumes those yet, so their
    // receivers are dropped and the listener's ignored sends stay silent.
    let (input_sink, _) = tokio::sync::broadcast::channel::<Vec<u8>>(256);
    let input_listener_sink = input_sink.clone();
    let input_ipc = args.input_ipc.clone();
    // The receivers are dropped: with no consumer, the listener's sends fail
    // and are ignored, instead of an unbounded queue growing for the life of
    // the host.
    let (cursor_tx, _) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let (input_stats_tx, _) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        ipc_listener::run_input_ipc_listener(
            input_ipc,
            input_listener_sink,
            cursor_tx,
            input_stats_tx,
        )
        .await
    });
    // A catalog host's window and picture come from the compositor's records.
    // `config.codec_id` is only this constructor's non-zero guard: which codec a
    // window carries is decided per window by the source map and the layer
    // entry, so this value names the reference codec, not a process-wide pin.
    let mut host = V4Host::new_with_catalog(
        factory,
        Arc::clone(&store),
        Box::new(importer),
        Arc::clone(&sources),
        V4HostConfig {
            window: 0,
            width: 0,
            height: 0,
            fps: 0,
            codec_id,
        },
    )
    .with_input_sink(Some(input_sink));
    // A compositor encode runs on its own thread when its factory says the
    // window may leave the loop, before any client can subscribe: the session
    // then reports the hold, so the compositor's buffer is acknowledged when
    // the last reader is done instead of when the host loop returned. A layer
    // window stays inline — its frame never enters the store a worker reads.
    // The owner loop selects on the host's encode wake, so a completion
    // reaches it without a polling tick.
    host.enable_worker_encodes();

    let (events, events_rx) = tokio::sync::mpsc::channel::<V4Event>(64);
    // The compositor's catalog socket. A missing compositor is not a failure:
    // bind creates the path and the catalog stays empty until one dials. A
    // path that exists and cannot be removed is different — silently serving an
    // empty catalog would look like "no windows" instead of a configuration
    // error, so it ends startup.
    let window_socket = args
        .window_ipc
        .clone()
        .unwrap_or_else(default_window_socket);
    let window = match WindowIpcServer::bind(&window_socket) {
        Ok(server) => {
            let server = Arc::new(server);
            let reader = tokio::spawn(window_ipc_loop(Arc::clone(&server), events.clone()));
            tracing::info!(
                socket = %window_socket.display(),
                "listening for the compositor catalog"
            );
            Some((server, reader))
        }
        Err(error) => {
            return Err(anyhow::Error::new(error).context(format!(
                "bind the compositor window IPC at {}",
                window_socket.display()
            )));
        }
    };

    // The layer's video IPC is the fallback producer for a window nescope
    // catalogs as `LAYER`: one process's layer serves one window, so the
    // sender's pid is the only attribution there is. The socket carries
    // `SO_PASSCRED`, the host maps the pid with the compositor's `LayerStream`
    // binding, and a frame from an unbound pid is dropped rather than guessed
    // at. A layer that cannot bind or never starts is not fatal here — the
    // compositor catalog is still served — so the loop is observed, not
    // selected on.
    //
    // Spawned only after the catalog socket is bound: a startup that fails
    // above must not leave a bound video path or a capture task behind.
    let (video_ipc, video_ipc_source) = args.v4_video_ipc();
    let layer_socket = video_ipc.clone();
    // No codec pin on this path. A window's codec is what the compositor's
    // `LayerStream` announced for it, and the hybrid factory holds that entry;
    // a process-wide pin here would drop a layer the host has an entry for, and
    // would do it before the host's per-window gate ever saw the frame.
    let capture =
        CaptureLoop::with_attribution(video_ipc, events.clone(), CaptureAttribution::SenderPid);
    tracing::info!(
        socket = %layer_socket.display(),
        source = video_ipc_source,
        "reading the layer's video IPC, attributing frames by sender pid"
    );
    let layer_capture = tokio::spawn(async move {
        // A bind failure here is the layer fallback being unavailable, not the
        // host: log it so an operator sees why no layer window ever streams.
        match capture.run().await {
            Ok(()) => tracing::info!("the layer capture loop ended"),
            Err(error) => tracing::warn!("the layer capture loop ended: {error:#}"),
        }
    });

    // The audio IPC: `neswire` describes its Opus stream once, then sends one
    // packet per frame. The reader admits them and hands them to the host loop
    // over a bounded channel; a forwarding task keeps this socket off the host
    // loop's select, exactly as the window IPC reader does. Task 4 turns these
    // events into a stream assignment and per-client media, so nothing is
    // forwarded to a client yet — the description is recorded and packets are
    // counted by `V4Host::on_audio`.
    //
    // A bind failure is audio missing, not the host: video and input still
    // serve, and the reason is in the log rather than a silently silent stream.
    let audio_socket = args.audio_ipc.clone();
    let (audio_tx, mut audio_rx) = tokio::sync::mpsc::channel::<AudioEvent>(AUDIO_EVENT_QUEUE);
    let (audio_stop, audio_stop_rx) = tokio::sync::oneshot::channel::<()>();
    let audio = match AudioIpcReader::bind(&audio_socket) {
        Ok(reader) => {
            tracing::info!(
                socket = %audio_socket.display(),
                "reading the encoder's audio IPC"
            );
            let reader = tokio::spawn(reader.run_until(audio_tx, async move {
                let _ = audio_stop_rx.await;
            }));
            let events = events.clone();
            let forward = tokio::spawn(async move {
                while let Some(event) = audio_rx.recv().await {
                    if events.send(V4Event::Audio(event)).await.is_err() {
                        tracing::info!("the v4 host is gone; stopping the audio forwarder");
                        break;
                    }
                }
            });
            Some((reader, forward, audio_stop))
        }
        Err(error) => {
            tracing::warn!(
                socket = %audio_socket.display(),
                "could not bind the audio IPC; v4 will run without audio: {error}"
            );
            None
        }
    };

    let builder = iroh::Endpoint::builder(presets::N0)
        .alpns(vec![ALPN_V4.to_vec()])
        .transport_config(crate::dgram::media_transport_config());
    let builder = apply_relay(builder, &args.relay)?;
    let endpoint = builder.bind().await?;
    let addr = endpoint.addr();
    tracing::info!("v4 endpoint online: {}", addr.id.fmt_short());
    tracing::info!(
        "v4 ticket: {}",
        NestriTicket::new(addr, ticket::generate_stream_name())
    );

    tracing::info!(
        codec_id,
        ceiling_kbps = max_bitrate_kbps,
        max_encoders,
        "v4 compositor host ready: catalog windows, one client, audio IPC read but not yet forwarded"
    );
    let server = V4Server::new(endpoint, host, events_rx);
    let server = match &window {
        Some((window, _)) => server.with_window_ipc(Arc::clone(window)),
        None => server,
    };
    let outcome = server.run().await;

    // The capture loop bound the layer's video path; stop it and remove the
    // path it actually bound, not the default it may have overridden.
    layer_capture.abort();
    let _ = std::fs::remove_file(&layer_socket);
    // The audio reader bound this path; stop it and remove what it bound. The
    // stop signal lets the reader return its counts between two datagrams, so
    // wait briefly for it to finish before aborting a task that may still be
    // parked in a read.
    if let Some((mut reader, forward, stop)) = audio {
        let _ = stop.send(());
        match tokio::time::timeout(std::time::Duration::from_millis(500), &mut reader).await {
            Ok(Ok(stats)) => tracing::info!(
                frames = stats.frames,
                dropped_full = stats.dropped_full,
                "the audio IPC reader stopped"
            ),
            Ok(Err(error)) => tracing::warn!("the audio IPC reader ended: {error}"),
            Err(_) => reader.abort(),
        }
        forward.abort();
        let _ = std::fs::remove_file(&audio_socket);
    }
    if let Some((_, reader)) = &window {
        reader.abort();
        let _ = std::fs::remove_file(&window_socket);
    }
    outcome
}

/// Serve the Plan 2A synthetic layer host.
///
/// Kept behind `--layer-capture`: one synthetic window, one client, frames
/// encoded by `nescapture` before they reach this process.
async fn run_v4_layer(args: Args, max_encoders: usize) -> Result<()> {
    tracing::info!(
        max_encoders,
        "layer-capture host: the compositor encoder budget does not apply"
    );

    // The layer's IPC frames are H.264 in the reference 2A configuration. A
    // profile naming any other codec is refused by the factory rather than
    // attached to bytes its client cannot decode. The same id is pinned in the
    // host config so a frame from a differently configured layer is dropped
    // instead of published under an H.264 session.
    let codec_id = CODEC_ID_H264;
    // The layer's picture, stated once: the factory refuses a profile that
    // disagrees with it and the catalog advertises exactly this.
    let format = CaptureFormat {
        width: 1920,
        height: 1080,
        fps: 60,
        bit_depth: 8,
        chroma: 0,
    };
    let commands = DatagramCommands::new(DatagramCommands::DEFAULT_PATH)
        .context("create the layer command socket")?;
    let factory = PreEncodedFactory::new(SYNTHETIC_WINDOW, codec_id, format, commands);
    let host = V4Host::new(
        factory,
        V4HostConfig {
            window: SYNTHETIC_WINDOW,
            width: format.width,
            height: format.height,
            fps: format.fps,
            codec_id,
        },
    );

    // The hub's own setting wins; `NESCAPTURE_IPC_PATH` is the fallback because
    // it is what the layer will actually dial when it is exported.
    let (video_ipc, video_ipc_source) = args.v4_video_ipc();
    tracing::info!(
        socket = %video_ipc.display(),
        source = video_ipc_source,
        "binding the layer's video IPC"
    );

    let (events, events_rx) = tokio::sync::mpsc::channel::<V4Event>(64);
    // Same rule as the compositor path: a missing compositor is an empty
    // catalog, but a path that cannot be unlinked or bound is a configuration
    // error that must not masquerade as "no windows".
    let window_socket = args
        .window_ipc
        .clone()
        .unwrap_or_else(default_window_socket);
    let window = match WindowIpcServer::bind(&window_socket) {
        Ok(server) => {
            let server = Arc::new(server);
            let reader = tokio::spawn(window_ipc_loop(Arc::clone(&server), events.clone()));
            tracing::info!(
                socket = %window_socket.display(),
                "listening for the compositor catalog"
            );
            Some((server, reader))
        }
        Err(error) => {
            return Err(anyhow::Error::new(error).context(format!(
                "bind the compositor window IPC at {}",
                window_socket.display()
            )));
        }
    };
    // Kept for shutdown: the loop binds this path, so cleanup must remove the
    // path it actually bound, not the default it might have overridden.
    let video_socket = video_ipc.clone();
    let capture = CaptureLoop::new(video_ipc, codec_id, events);
    // Refuse a configuration that cannot produce the pinned codec before the
    // endpoint exists: otherwise every frame is dropped and the client waits on
    // a stream that will never show a picture.
    capture.startup_check()?;

    let builder = iroh::Endpoint::builder(presets::N0)
        .alpns(vec![ALPN_V4.to_vec()])
        .transport_config(crate::dgram::media_transport_config());
    let builder = apply_relay(builder, &args.relay)?;
    let endpoint = builder.bind().await?;
    let addr = endpoint.addr();
    tracing::info!("v4 endpoint online: {}", addr.id.fmt_short());
    tracing::info!(
        "v4 ticket: {}",
        NestriTicket::new(addr, ticket::generate_stream_name())
    );

    let mut capture_task = tokio::spawn(capture.run());

    tracing::info!("v4 host ready: one synthetic window, one client, no FEC and no audio");
    // The server accepts for as long as the endpoint and the capture are alive:
    // a failed handshake, a refused second client or a disconnect does not
    // return from it, so the capture task is only aborted when there is no
    // capture left to serve or no endpoint to accept on.
    let server = V4Server::new(endpoint, host, events_rx);
    let server = match &window {
        Some((window, _)) => server.with_window_ipc(Arc::clone(window)),
        None => server,
    };
    let running = server.run();
    let outcome = tokio::select! {
        served = running => {
            capture_task.abort();
            served
        }
        // The capture socket is gone: no media can arrive, so the session is
        // over even if a client is still connected. Surface the reason.
        captured = &mut capture_task => match captured {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(error) => Err(error.into()),
        },
    };

    // The loop bound this path, whatever chose it; leaving the file behind
    // makes the next run's stale-socket cleanup do work that belongs here.
    let _ = std::fs::remove_file(&video_socket);
    if let Some((_, reader)) = &window {
        reader.abort();
        let _ = std::fs::remove_file(&window_socket);
    }
    outcome
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();

    if args.layer_capture && !args.v4 {
        tracing::warn!(
            "--layer-capture has no effect without --v4; it only selects the v4 host's source"
        );
    }

    if args.v4 {
        return run_v4(args).await;
    }

    let builder = iroh::Endpoint::builder(presets::N0)
        .alpns(ALPNS.iter().map(|a| a.to_vec()).collect::<Vec<_>>())
        .transport_config(crate::dgram::media_transport_config());
    let builder = apply_relay(builder, &args.relay)?;

    match args.max_bitrate_kbps {
        Some(kbps) => tracing::info!("video ceiling: {kbps} kbps, from the boot descriptor"),
        None => tracing::warn!(
            "no video ceiling on the boot descriptor; using {DEFAULT_MAX_BITRATE_KBPS} kbps. \
             A box sized by a tier is told its ceiling -- if this is one, the descriptor did \
             not carry it."
        ),
    }

    let endpoint = builder.bind().await?;
    let endpoint_addr = endpoint.addr();
    let ep_id = endpoint_addr.id;
    tracing::info!("endpoint online: {}", ep_id.fmt_short());

    // Input broadcast channel: input reader -> input IPC listener -> nescope
    let (input_broadcast_tx, _) = tokio::sync::broadcast::channel::<Vec<u8>>(256);

    // Cursor channel: IPC listener (read side) -> client sessions -> desktop-app
    let (cursor_tx, mut cursor_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();

    // Nescope stats channel: IPC listener -> client sessions
    let (nescope_stats_tx, mut nescope_stats_rx) =
        tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();

    let session_manager = Arc::new(SessionManager::new(args.pyrowave_kbps));

    // One controller for the box, not one per client: there is one encoder, so
    // there is one bitrate, and the client having the worst time is the one it
    // has to answer.
    let box_ceiling_kbps = args.max_bitrate_kbps.unwrap_or(DEFAULT_MAX_BITRATE_KBPS);
    let controller = Arc::new(tokio::sync::Mutex::new(control::Controller::new(
        control::Limits::new(box_ceiling_kbps),
    )));

    // IDR / encode settings command channel: input reader → nescapture
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    {
        let mgr = session_manager.clone();
        tokio::spawn(async move {
            let cmd_path = std::path::PathBuf::from("/tmp/nescapture-cmd.sock");
            while let Some(mut bytes) = cmd_rx.recv().await {
                fill_pyrowave_packet_size(&mut bytes, mgr.pyro_packet_size().await);
                if let Ok(sock) = std::os::unix::net::UnixDatagram::unbound() {
                    if sock.send_to(&bytes, &cmd_path).is_err() {
                        tracing::warn!("nescapture cmd send failed at {}", cmd_path.display());
                    }
                }
            }
        });
    }

    // Spawn cursor relay
    {
        let mgr = session_manager.clone();
        tokio::spawn(async move {
            while let Some(data) = cursor_rx.recv().await {
                mgr.broadcast_cursor(data).await;
            }
        });
    }

    // Spawn nescope stats relay
    {
        let mgr = session_manager.clone();
        tokio::spawn(async move {
            while let Some(data) = nescope_stats_rx.recv().await {
                mgr.broadcast_stats(data).await;
            }
        });
    }

    // Spawn periodic hub stats
    {
        let mgr = session_manager.clone();
        let audio_channels = args.audio_channels as u8;
        // The configured target is worth saying once, here, where it is a fact
        // about this hub's arguments. It is deliberately not what gets reported
        // in the stats below -- see `SessionManager::audio_bitrate_kbps`.
        tracing::info!(
            "audio configured for {}ch at {}kbps/channel; stats report measured ingest",
            args.audio_channels,
            args.audio_bitrate_per_channel
        );
        let controller = controller.clone();
        let cmd_tx = cmd_tx.clone();
        tokio::spawn(async move {
            // Ten times a second, and only when asked for. Pairs with
            // nescapture's rate probe: that measures how fast the encoder
            // follows a new bitrate, this shows how fast the queue downstream
            // of it responds, and the slower of the two is the fastest a
            // control loop can usefully run. At one sample a second neither is
            // visible -- a queue that fills and drains inside a second looks
            // like a queue that was never there.
            if std::env::var("NESHUB_BACKLOG_TRACE").is_ok_and(|v| v != "0" && !v.is_empty()) {
                let mgr = mgr.clone();
                let controller = controller.clone();
                tokio::spawn(async move {
                    let mut fast = tokio::time::interval(std::time::Duration::from_millis(100));
                    tracing::info!("backlog trace on, 10 Hz");
                    loop {
                        fast.tick().await;
                        let backlogs = mgr.backlog_bytes().await;
                        if backlogs.is_empty() {
                            continue;
                        }
                        let target = controller.lock().await.target_kbps();
                        for bytes in backlogs {
                            // Against the target rather than a measured drain:
                            // this is a trace to read afterwards, and a number
                            // divided by a second measurement is two things
                            // moving at once.
                            let ms = bytes.saturating_mul(8) / u64::from(target.max(1));
                            tracing::info!("backlog {ms} ms ({bytes} bytes) at {target} kbps");
                        }
                    }
                });
            }

            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            let mut pyro_skipping = false;
            loop {
                interval.tick().await;

                // One decision a second, on the same tick as the stats, because
                // a report describes the second that just passed and there is
                // nothing to gain from deciding more often than they arrive.
                {
                    let clients = mgr.client_count().await;
                    let (report, path, self_inflicted) = mgr.worst_report().await;
                    let mut controller = controller.lock().await;
                    if let Some(kbps) = controller.tick(clients, report, path, self_inflicted) {
                        let mut cmd = vec![nesprotocol::MSG_ENCODE_SETTINGS];
                        nesprotocol::encode_bitrate_only(&mut cmd, kbps);
                        if cmd_tx.send(cmd).is_err() {
                            tracing::warn!("encoder command channel closed");
                        } else {
                            // Trace, not info: under a path that keeps moving
                            // this fires every second, and a per-second line at
                            // info buries everything worth reading.
                            tracing::trace!(
                                "video ceiling {}/{} kbps: {:?}",
                                kbps,
                                controller.limits().ceiling_kbps,
                                controller.reason(),
                            );
                        }
                    }
                }

                // Said when skipping starts and when it stops, and otherwise
                // only at debug: a path that cannot carry the rate skips every
                // second until somebody lowers it.
                let skipped = mgr.take_pyro_skipped().await;
                if skipped > 0 && !pyro_skipping {
                    tracing::warn!(
                        "skipping PyroWave frames: the path is not carrying the rate \
                         ({skipped} this second)"
                    );
                } else if skipped == 0 && pyro_skipping {
                    tracing::info!("no longer skipping PyroWave frames");
                } else if skipped > 0 {
                    tracing::debug!("{skipped} PyroWave frames skipped this second");
                }
                pyro_skipping = skipped > 0;

                let clients = mgr.client_count().await as u8;
                let (key_bps, delta_bps, keyframes) = mgr.video_breakdown();
                let (pipeline_p50_ms, pipeline_p95_ms, pipeline_max_ms) = mgr.pipeline_delays();
                let audio_kbps = mgr.audio_bitrate_kbps();
                let relay_ms = mgr.relay_ms();
                let mut buf = Vec::with_capacity(34);
                nesprotocol::stats::encode_hub_stats(
                    &mut buf,
                    clients,
                    key_bps.saturating_add(delta_bps),
                    relay_ms,
                    audio_kbps,
                    audio_channels,
                );
                {
                    let controller = controller.lock().await;
                    nesprotocol::stats::encode_video_breakdown(
                        &mut buf,
                        &nesprotocol::stats::VideoBreakdown {
                            key_bps,
                            delta_bps,
                            keyframes,
                            target_kbps: controller.target_kbps(),
                            ceiling_kbps: controller.limits().ceiling_kbps,
                            reason: controller.reason() as u8,
                            manual: u8::from(controller.mode() == nesprotocol::ControlMode::Manual),
                            box_ceiling_kbps: controller.box_ceiling_kbps(),
                            pipeline_p50_ms,
                            pipeline_p95_ms,
                            pipeline_max_ms,
                            backlog_ms: controller.backlog_ms().min(u32::from(u16::MAX)) as u16,
                        },
                    );
                }
                mgr.broadcast_stats(buf).await;
            }
        });
    }

    // ── Accept mode: generate ticket, wait for desktop-app to connect ─────
    let stream_name = ticket::generate_stream_name();
    // For the log line below only. What a reader of the socket gets is built
    // per read from the endpoint itself, because the addresses this can be
    // reached at are not all known yet.
    let ticket = NestriTicket::new(endpoint_addr, stream_name.clone());

    tracing::info!("╔═══════════════╗");
    tracing::info!("║ NESTRI TICKET ║");
    tracing::info!("╚═══════════════╝");
    tracing::info!("{ticket}\n");

    // Spawn IPC listeners

    let video_ipc = args.video_ipc();
    let audio_ipc = args.audio_ipc.clone();
    let input_ipc = args.input_ipc.clone();
    let stats_ipc = args.stats_ipc.clone();
    let stats_tx_clone = nescope_stats_tx.clone();
    tokio::spawn({
        let mgr = session_manager.clone();
        async move { ipc_listener::run_video_listener(video_ipc, mgr).await }
    });
    tokio::spawn({
        let mgr = session_manager.clone();
        async move { ipc_listener::run_audio_listener(audio_ipc, mgr).await }
    });
    let input_ipc_tx = input_broadcast_tx.clone();
    let cursor_ipc_tx = cursor_tx.clone();
    let ns_tx = nescope_stats_tx.clone();
    tokio::spawn({
        async move {
            ipc_listener::run_input_ipc_listener(input_ipc, input_ipc_tx, cursor_ipc_tx, ns_tx)
                .await
        }
    });
    tokio::spawn({
        let stx = stats_tx_clone.clone();
        async move { ipc_listener::run_stats_ipc_listener(stats_ipc, stx).await }
    });

    tokio::spawn({
        let mgr = session_manager.clone();
        let gamepad_ipc = args.gamepad_ipc.clone();
        async move { ipc_listener::run_gamepad_ipc_listener(gamepad_ipc, mgr).await }
    });

    let ticket_ipc = args.ticket_ipc.clone();
    tokio::spawn({
        // The endpoint rather than a ticket made from it: the addresses it can
        // be reached at are not all known yet, and whoever reads this socket
        // re-reads it so that a better one can replace the first.
        let endpoint = endpoint.clone();
        let stream_name = stream_name.clone();
        let sessions = session_manager.clone();
        async move {
            ipc_listener::run_ticket_ipc_listener(ticket_ipc, endpoint, stream_name, sessions).await
        }
    });

    // Accept loop
    let ep = endpoint.clone();
    let mgr = session_manager.clone();
    let accept_handle = tokio::spawn(async move {
        while let Some(incoming) = ep.accept().await {
            match incoming.await {
                Ok(conn) => {
                    let remote_id = conn.remote_id();
                    // A client opens one connection per kind of traffic, so the
                    // ALPN says which this is and the endpoint id says whose.
                    let Some(carrier) = Carrier::from_alpn(conn.alpn()) else {
                        tracing::warn!(
                            remote = %remote_id.fmt_short(),
                            "connection with an unknown ALPN; closing"
                        );
                        conn.close(0u32.into(), b"unknown alpn");
                        continue;
                    };
                    tracing::info!(
                        remote = %remote_id.fmt_short(),
                        carrier = carrier.label(),
                        "client connected"
                    );
                    mgr.attach(
                        remote_id,
                        carrier,
                        conn.clone(),
                        input_broadcast_tx.clone(),
                        cmd_tx.clone(),
                        controller.clone(),
                    )
                    .await;
                    let mgr_clone = mgr.clone();
                    let controller = controller.clone();
                    let cmd_tx = cmd_tx.clone();
                    tokio::spawn(async move {
                        conn.closed().await;
                        // Any one of them going means the session goes. A client
                        // left holding audio and input but no video is not a
                        // degraded session, it is a stuck one, and a clean
                        // reconnect is both simpler to reason about and quicker
                        // than whatever partial recovery would be built here.
                        tracing::debug!(
                            remote = %remote_id.fmt_short(),
                            carrier = carrier.label(),
                            "carrier closed, ending session"
                        );
                        mgr_clone
                            .remove_session(&remote_id, &controller, &cmd_tx)
                            .await;
                    });
                }
                Err(e) => {
                    tracing::warn!("incoming connection failed: {e}");
                }
            }
        }
        tracing::info!("accept loop exited");
    });

    // Not wired to anything today. Kept because the capture works and "show me
    // what the guest is displaying" is the first question when a payload
    // renders black.
    let _screenshots = match screenshot::listen(&args.screenshot_ipc) {
        Ok(connection) => Some(connection),
        Err(e) => {
            tracing::warn!("screenshots unavailable: {e:#}");
            None
        }
    };

    tracing::info!("neshub running, ctrl+c to stop");
    tokio::signal::ctrl_c().await?;
    tracing::info!("shutting down..");
    endpoint.close().await;
    accept_handle.abort();

    let _ = std::fs::remove_file(args.video_ipc());
    let _ = std::fs::remove_file(&args.audio_ipc);
    let _ = std::fs::remove_file(&args.input_ipc);
    let _ = std::fs::remove_file(&args.stats_ipc);
    let _ = std::fs::remove_file(&args.gamepad_ipc);
    let _ = std::fs::remove_file("/tmp/nescapture-cmd.sock");
    let _ = std::fs::remove_file(&args.ticket_ipc);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_VIDEO_IPC, FALLBACK_PYRO_PACKET_BYTES, fill_pyrowave_packet_size,
        resolve_max_bitrate, resolve_max_encoders, resolve_v4_video_ipc,
    };
    use std::path::PathBuf;

    use nesprotocol::{
        CODEC_AV1, CODEC_PYROWAVE, EncodeSettings, MSG_ENCODE_SETTINGS, MSG_IDR_REQUEST, RC_CBR,
    };

    fn command(codec: u8) -> Vec<u8> {
        let mut cmd = vec![MSG_ENCODE_SETTINGS];
        nesprotocol::encode_settings(
            &mut cmd,
            &EncodeSettings {
                codec,
                rate_control: RC_CBR,
                value: 300_000,
                bit_depth: Some(0),
                chroma: Some(1),
                packet_size: None,
            },
        );
        cmd
    }

    #[test]
    fn an_explicit_video_ipc_wins_over_the_layers_own_setting() {
        let hub = PathBuf::from("/run/nestri/video.sock");
        let layer = PathBuf::from("/tmp/layer-video.sock");

        assert_eq!(
            resolve_v4_video_ipc(Some(hub.clone()), Some(layer.clone())),
            (hub.clone(), "--video-ipc/NESTRI_VIDEO_IPC"),
            "a path the operator named is the path that gets bound"
        );
        assert_eq!(
            resolve_v4_video_ipc(None, Some(layer.clone())),
            (layer, "NESCAPTURE_IPC_PATH"),
            "with no hub setting, the layer's own socket is the only one that receives"
        );
        assert_eq!(
            resolve_v4_video_ipc(None, None),
            (PathBuf::from(DEFAULT_VIDEO_IPC), "default")
        );
    }

    /// A budget of zero is refused at startup, where the setting is named, not
    /// at the first subscription that can never be served.
    #[test]
    fn a_zero_encoder_budget_is_refused() {
        let err = resolve_max_encoders(0).expect_err("zero encoders cannot serve a client");
        assert!(
            err.to_string().contains("max-encoders"),
            "the failure names the setting: {err}"
        );
        assert_eq!(resolve_max_encoders(1).expect("one is a budget"), 1);
        assert_eq!(resolve_max_encoders(8).expect("eight is a budget"), 8);
    }

    /// A ceiling of zero would make the encoder factory refuse every profile;
    /// it is refused before anything is bound, where the setting has a name.
    #[test]
    fn a_zero_bitrate_ceiling_is_refused() {
        let err = resolve_max_bitrate(Some(0)).expect_err("zero is not a ceiling");
        assert!(
            err.to_string().contains("max-bitrate"),
            "the failure names the setting: {err}"
        );
        assert_eq!(resolve_max_bitrate(Some(8_000)).expect("a ceiling"), 8_000);
        assert_eq!(
            resolve_max_bitrate(None).expect("the default stands in"),
            super::DEFAULT_MAX_BITRATE_KBPS,
            "nobody naming a ceiling gets the conservative default"
        );
    }

    #[test]
    fn a_pyrowave_command_leaves_with_the_paths_packet_size() {
        let mut cmd = command(CODEC_PYROWAVE);
        fill_pyrowave_packet_size(&mut cmd, Some(1440));
        let s = nesprotocol::decode_encode_settings_ext(&cmd[1..]).unwrap();
        assert_eq!(s.packet_size, Some(1440));
        assert_eq!(
            (s.value, s.chroma),
            (300_000, Some(1)),
            "nothing else moved"
        );

        let mut cmd = command(CODEC_PYROWAVE);
        fill_pyrowave_packet_size(&mut cmd, None);
        let s = nesprotocol::decode_encode_settings_ext(&cmd[1..]).unwrap();
        assert_eq!(s.packet_size, Some(FALLBACK_PYRO_PACKET_BYTES as u16));
    }

    #[test]
    fn every_other_command_passes_untouched() {
        for cmd in [command(CODEC_AV1), vec![MSG_IDR_REQUEST], vec![]] {
            let mut sent = cmd.clone();
            fill_pyrowave_packet_size(&mut sent, Some(1440));
            assert_eq!(sent, cmd);
        }
    }
}

#[cfg(test)]
mod window_socket_tests {
    use super::window_socket_in;

    /// The hub and the compositor must agree on the default path without an
    /// explicit flag; a per-user runtime directory is the shared place.
    #[test]
    fn the_window_socket_defaults_to_the_runtime_directory() {
        assert_eq!(
            window_socket_in(Some("/run/user/1000".into())),
            std::path::PathBuf::from("/run/user/1000/nestri-window.sock")
        );
        assert_eq!(
            window_socket_in(None),
            std::path::PathBuf::from("/tmp/nestri-window.sock")
        );
        assert_eq!(
            window_socket_in(Some("".into())),
            std::path::PathBuf::from("/tmp/nestri-window.sock"),
            "an empty variable names no runtime directory"
        );
    }
}
