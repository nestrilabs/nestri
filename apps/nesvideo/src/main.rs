use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};
use clap::Parser;
use nesclient::NestriTicket;
use nesprotocol::v4::control::WindowInfo;
use nesprotocol::v4::ids::WindowId;
use nesvideo::input::KeyMode;

use nesvideo::multi::{
    CatalogConnection, CatalogEvent, CatalogMode, MultiConfig, MultiWindowApp, WindowPlan,
    catalog_profile, plan_windows,
};

#[derive(Parser, Debug)]
#[command(name = "nesvideo")]
#[command(about = "The reference client: a window, a transport, and nesrecon")]
struct Args {
    /// Connect to a live session.
    ///
    /// Mutually exclusive with `--from-file`. With neither, nesvideo opens a
    /// list of hosts on this network (`neslet agent --lan`) to pick a game
    /// from.
    #[arg(long, conflicts_with = "from_file")]
    ticket: Option<String>,

    /// Use the v4 wire: one client, one window.
    ///
    /// Connects the v4 transport, subscribes to the host's single window and
    /// presents it in this window. Bypasses the v2 receiver entirely. `--codec`
    /// and `--bitrate-kbps` become the negotiated profile instead of a request
    /// on an established v2 session.
    #[arg(long, conflicts_with = "from_file")]
    v4: bool,

    /// Present this v4 catalog window, by id, instead of the primary hint.
    ///
    /// An id the host does not catalogue is an error; it is never silently
    /// replaced by the primary window. Requires `--v4`.
    #[arg(long, value_name = "ID", conflicts_with = "list_windows")]
    window: Option<u64>,

    /// Present these v4 catalog windows, in this order.
    ///
    /// A comma-separated list of catalog ids. The user's order is kept and a
    /// repeated id is presented once; an id the host does not catalogue is an
    /// error. Requires `--v4`, and is mutually exclusive with `--window`,
    /// `--all` and `--list-windows`.
    #[arg(
        long,
        value_name = "ID,ID,...",
        value_delimiter = ',',
        conflicts_with_all = ["window", "all", "list_windows"]
    )]
    windows: Option<Vec<u64>>,

    /// Present every open window in the v4 host's catalog.
    ///
    /// Catalog order is kept. A window whose committed picture size is zero
    /// is refused rather than given a default. Requires `--v4`, and is
    /// mutually exclusive with `--window`, `--windows` and `--list-windows`.
    #[arg(long, conflicts_with_all = ["window", "windows", "list_windows"])]
    all: bool,

    /// Print the v4 host's window catalog, one entry per line, and exit.
    ///
    /// Connects, reads the catalog and closes without subscribing and without
    /// starting a decoder. Requires `--v4` and `--ticket`.
    #[arg(long)]
    list_windows: bool,

    /// How a controller's keys are expressed: `logical` (the default) sends
    /// the symbol the client's layout labels, `physical` sends the USB HID
    /// position. Requires `--v4`.
    ///
    /// Logical mode follows the client: a key labelled `W` on an AZERTY client
    /// reaches a QWERTY host as `w`. Physical mode keeps the position: the same
    /// key reaches the host as the key in that position, `z`. A held key keeps
    /// the mode it was pressed in; only the next mapped event uses a new one.
    #[arg(long, value_name = "MODE", value_parser = ["logical", "physical"])]
    input_mode: Option<String>,

    /// Replay an Annex-B elementary stream from disk instead of connecting.
    ///
    /// This is the deterministic input a measurement needs — a live stream is
    /// not repeatable, and per decision 0038 a comparison run on unrepeatable
    /// input cannot gate anything. Produce one with:
    ///
    ///   ffmpeg -i in.mp4 -c:v copy -bsf:v h264_mp4toannexb out.h264
    #[arg(long, value_name = "FILE")]
    from_file: Option<PathBuf>,

    /// Codec of `--from-file`. AV1 is not supported from file (no Annex-B).
    #[arg(long, default_value = "h264", value_parser = ["h264", "h265"])]
    file_codec: String,

    /// Frames per second for `--from-file`. `0` means lockstep: send one access
    /// unit, wait for it to be rendered, send the next.
    ///
    /// **Use 0 for any measurement.** The render loop takes frames newest-wins,
    /// so a source that runs ahead drops frames silently, and a frame dump with
    /// holes cannot be aligned against a reference.
    #[arg(long, default_value_t = 0)]
    file_fps: u32,

    /// Loop the file instead of stopping at the end. For eyeballing, not for
    /// measuring.
    #[arg(long)]
    file_loop: bool,

    /// Write every reconstructed frame to this directory, plus a `run.json`
    /// sidecar recording the parameters, the GPU and the per-pass timings.
    ///
    /// Requires `--from-file` with `--file-fps 0`. A dump taken at a fixed frame
    /// rate has holes in it — the render loop takes frames newest-wins — and
    /// decision 0038's terms need frame `n` of one run to be frame `n` of the
    /// other, so a dump with holes cannot be compared with anything.
    #[arg(long, value_name = "DIR")]
    dump_frames: Option<PathBuf>,

    /// The reconstruction chain to run, in order, e.g. `deblock,easu,cas`.
    /// Empty (`--passes ""`) runs none. Defaults to the interactive chain.
    #[arg(long, value_name = "LIST")]
    passes: Option<String>,

    /// Override one pass parameter, e.g. `--pass-param cas.sharpness=0.4`.
    /// Repeatable. This is the axis a sweep moves along; whatever is set here
    /// ends up in `run.json`, so a run always says what produced it.
    #[arg(long, value_name = "PASS.KEY=VALUE")]
    pass_param: Vec<String>,

    /// Force an exact output resolution, e.g. `1920x1080`, instead of going
    /// fullscreen.
    ///
    /// Every reconstruction pass writes at surface size, so this is the target
    /// side of "540p reconstructed to 1080p". Two runs being compared must have
    /// used the same value.
    #[arg(long, value_name = "WxH")]
    output_size: Option<String>,

    /// How to read the stream's YUV samples: `sdr` is full-range BT.709,
    /// `hdr` is full-range BT.2100 PQ (BT.2020 non-constant-luminance matrix).
    ///
    /// Both are full range. Limited range and BT.601 are not options because
    /// nothing that feeds this produces them.
    #[arg(long, default_value = "sdr", value_parser = ["sdr", "hdr"])]
    colour_space: String,

    /// Reordering tolerance in milliseconds.
    #[arg(long, default_value_t = nesvideo::DEFAULT_REORDER_TOLERANCE)]
    reorder_tolerance: usize,

    /// Ask the sender for this video bitrate, in kbps, on connect.
    ///
    /// On the v4 wire (`--v4`) this is the profile's initial target, the one
    /// piece of the profile that may move later without renegotiation.
    ///
    /// The encoder's own default is 10000, which is more than many real paths
    /// carry. Offering 10 Mbps to a link that sustains 3 does not degrade the
    /// picture, it removes it: nothing paces the sender down, so most fragments
    /// are dropped, every multi-fragment frame arrives incomplete, and since a
    /// keyframe is the largest frame of all it never completes either. The
    /// result is a permanently black screen that no amount of waiting fixes,
    /// while audio — small enough to fit one datagram — plays on perfectly.
    ///
    /// Until the sender responds to congestion on its own, this is the control
    /// that makes such a path usable, and it had no way to be set: no flag, no
    /// environment variable reaching the encoder, only a slider behind an
    /// undiscoverable keystroke.
    #[arg(long = "bitrate-kbps", visible_alias = "bitrate", value_name = "KBPS")]
    bitrate_kbps: Option<u32>,

    /// Ask the sender for this codec on connect, instead of letting it pick
    /// the best both ends can do.
    ///
    /// For testing one codec's path without going through the overlay. The
    /// sender still refuses what its hardware cannot encode.
    ///
    /// `pyrowave` is the LAN codec: hundreds of Mbit/s, at `--bitrate-kbps` or
    /// the hub's default without one.
    ///
    /// On the v4 wire (`--v4`) PyroWave is refused: the 2A host has no v4
    /// PyroWave framing yet.
    #[arg(long, value_parser = ["av1", "h265", "h264", "pyrowave"])]
    codec: Option<String>,

    /// PyroWave's chroma format. Ignored for other codecs.
    #[arg(long, value_parser = ["420", "444"])]
    chroma: Option<String>,

    /// Ask the sender for this bit depth on connect.
    #[arg(long, value_parser = ["8", "10"])]
    depth: Option<String>,
}

/// The app this run presents.
///
/// `Single` is the existing one-window [`nesvideo::NestriApp`], including its
/// "host has no primary hint" case; `Multi` is a settled plan for
/// [`MultiWindowApp`]. The choice is made before any presenter exists.
#[derive(Debug, Clone, PartialEq, Eq)]
enum V4Presentation {
    Single(Option<WindowId>),
    Multi(WindowPlan),
}

/// The catalog ids a refusal can offer, for its message.
fn available_windows(catalog: &[WindowInfo]) -> String {
    if catalog.is_empty() {
        "none".to_owned()
    } else {
        catalog
            .iter()
            .map(|info| info.id.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Refuse the single-window measurement flags the multi-window path cannot
/// apply.
///
/// Each `Reconstructor` in the multi path is built with its own surface and no
/// chain/colour/output settings, so accepting these would silently present
/// defaults while the run looked configured. They are startup errors, the same
/// way `--depth`, `--chroma` and `--dump-frames` are for `--v4`.
fn refuse_multi_measurement_flags(args: &Args) -> Result<()> {
    if args.output_size.is_some() {
        bail!(
            "--output-size is a single-window measurement flag and is not supported with --all/--windows"
        );
    }
    if args.colour_space != "sdr" {
        bail!(
            "--colour-space {} is not supported with --all/--windows: the multi path presents SDR",
            args.colour_space
        );
    }
    if args.passes.is_some() {
        bail!(
            "--passes is a single-window reconstruction flag and is not supported with --all/--windows"
        );
    }
    if !args.pass_param.is_empty() {
        bail!(
            "--pass-param is a single-window reconstruction flag and is not supported with --all/--windows"
        );
    }
    Ok(())
}

/// Choose the presentation from the CLI selection and the settled catalog.
///
/// Pure: it reads `args` and `catalog` and returns either the choice or the
/// typed refusal. `--all` and `--windows` build their plan here from the same
/// settled snapshot `main` already fetched; the presenters do not rediscover
/// the catalog. `--list-windows` is a read, so it keeps the single-window path
/// and `main` prints and returns before creating either app.
fn presentation(args: &Args, catalog: &[WindowInfo]) -> Result<V4Presentation> {
    if args.list_windows {
        return Ok(V4Presentation::Single(None));
    }

    if args.all || args.windows.is_some() {
        refuse_multi_measurement_flags(args)?;
        let requested = args.windows.as_deref().unwrap_or(&[]);
        let plan = plan_windows(catalog, requested, args.all).map_err(|error| {
            anyhow::anyhow!(
                "{error}; {} window(s) available: {}",
                catalog.len(),
                available_windows(catalog)
            )
        })?;
        // A settled catalog with no entries is not a presentation of nothing:
        // it is a startup error, the same as before multi-window existed.
        if plan.windows.is_empty() {
            bail!("the v4 host's window catalog is empty; there is nothing to present");
        }
        return Ok(V4Presentation::Multi(plan));
    }

    let chosen = nesvideo::v4::choose_window(catalog, args.window);
    if let Some(requested) = args.window
        && chosen.is_none()
    {
        bail!(
            "window {requested} is not in the host's catalog; {} window(s) available: {}",
            catalog.len(),
            available_windows(catalog)
        );
    }
    Ok(V4Presentation::Single(chosen))
}

/// Which windows the follow-up catalog may add to this run.
///
/// `--all` follows every later open. `--windows` admits only the planned ids,
/// which are exactly the ids the user named; a later open is not presented.
/// The mode never changes what an already planned window does.
fn catalog_mode(args: &Args, plan: &WindowPlan) -> CatalogMode {
    if args.all {
        CatalogMode::All
    } else {
        CatalogMode::Only(plan.windows.iter().map(|spec| spec.id).collect())
    }
}

/// How a controller's keys are expressed on the wire.
///
/// `--input-mode` is optional and means `logical` when absent, matching the
/// `ControlUi` default. Clap already restricts the two accepted spellings, so
/// an unknown value never reaches this function.
fn input_mode(args: &Args) -> KeyMode {
    match args.input_mode.as_deref() {
        None | Some("logical") => KeyMode::Logical,
        Some("physical") => KeyMode::Physical,
        Some(other) => unreachable!("clap admits only logical and physical, got {other:?}"),
    }
}

/// Follow the host's catalog for as long as the multi-window app runs.
///
/// One catalog connection, opened with the catalog profile: it selects no
/// window and reads no media. Every update is forwarded to the event loop. A
/// failed read sends `Lost`; a clean end sends `Closed`. Neither touches a
/// presenter or the stop flag: the app records the end and keeps presenting,
/// because each presenter's stream is a separate connection.
async fn follow_catalog(
    ticket: NestriTicket,
    proxy: winit::event_loop::EventLoopProxy<CatalogEvent>,
    stop: Arc<AtomicBool>,
) {
    let mut connection = tokio::select! {
        result = CatalogConnection::open(&ticket, catalog_profile()) => match result {
            Ok(connection) => connection,
            Err(error) => {
                let _ = proxy.send_event(CatalogEvent::Lost(format!("{error:#}")));
                return;
            }
        },
        () = stop_requested(&stop) => return,
    };

    loop {
        let next = tokio::select! {
            result = connection.next() => result,
            () = stop_requested(&stop) => return,
        };
        match next {
            Ok(Some(update)) => {
                if proxy.send_event(CatalogEvent::Update(update)).is_err() {
                    // The event loop is gone; nothing left to update.
                    return;
                }
            }
            Ok(None) => {
                let _ = proxy.send_event(CatalogEvent::Closed);
                return;
            }
            Err(error) => {
                let _ = proxy.send_event(CatalogEvent::Lost(format!("{error:#}")));
                return;
            }
        }
    }
}

/// Resolve when the app-level stop flag is set.
///
/// The flag is a plain atomic, so this polls it. The interval bounds how long
/// a blocked catalog read can keep the task alive after the app stops; the
/// runtime's own drop is the hard stop.
async fn stop_requested(stop: &Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Run the multi-window app with one follow-up catalog connection.
///
/// The runtime is built here: the multi-window app is the whole presentation
/// and returns when its event loop exits. The catalog task is spawned on that
/// runtime and reaches the event loop through its proxy; `stop` is the same
/// app-level flag the presenters observe.
fn run_multi(
    plan: WindowPlan,
    mode: CatalogMode,
    config: MultiConfig,
    stop: Arc<AtomicBool>,
    ticket: NestriTicket,
    codec: nesrecon::VideoCodec,
    bitrate_kbps: u32,
    input_mode: KeyMode,
) -> Result<()> {
    tracing::info!(
        windows = plan.windows.len(),
        ?codec,
        bitrate_kbps,
        ?input_mode,
        "starting multi-window v4 presentation"
    );

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    let _guard = runtime.enter();

    let event_loop = winit::event_loop::EventLoop::<CatalogEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let mut app = MultiWindowApp::new(plan, config, mode, stop.clone());
    app.set_input_mode(input_mode);
    runtime.spawn(follow_catalog(ticket, proxy, stop));
    event_loop.run_app(&mut app)?;
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();

    // `--list-windows` prints data on stdout, so its logs go to stderr and a
    // caller can read the catalog without filtering trace lines out of it. The
    // interactive path keeps the subscriber's default writer.
    let filter = || {
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"))
    };
    if args.list_windows {
        tracing_subscriber::fmt()
            .with_env_filter(filter())
            .with_writer(std::io::stderr)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter()).init();
    }

    // `--window`, `--windows`, `--all` and `--list-windows` are selections in
    // a v4 catalog; without `--v4` there is no catalog to select from.
    // `--input-mode` is likewise a v4 control-path option: accepting it on the
    // v2 path would advertise a behaviour that path does not have.
    if !args.v4
        && (args.window.is_some()
            || args.windows.is_some()
            || args.all
            || args.list_windows
            || args.input_mode.is_some())
    {
        bail!(
            "--window, --windows, --all, --list-windows and --input-mode select or configure a v4 \
             session; pass --v4"
        );
    }
    if args.window == Some(0) {
        bail!("window 0 is not a v4 window id: ids start at 1");
    }

    // The v4 slice has no depth, chroma or frame-dump path: the profile is
    // fixed 8-bit 4:2:0 and there is no file source behind it. Accepting these
    // would advertise behaviour the path does not have, so refuse to start.
    if args.v4 {
        if args.depth.is_some() {
            bail!("--v4 has no --depth: the 2A profile is always 8-bit");
        }
        if args.chroma.is_some() {
            bail!("--v4 has no --chroma: the 2A profile is always 4:2:0");
        }
        if args.dump_frames.is_some() {
            bail!("--dump-frames is a v2 file-source measurement and is not supported with --v4");
        }
    }

    // The app-level stop flag. The multi-window branch shares this same flag
    // with its app and catalog task; the single-window path keeps it as before.
    let stop_signal = Arc::new(AtomicBool::new(false));
    // Resolved once, before either presenter exists: both paths receive the
    // same mode and neither re-parses the CLI.
    let input_mode = input_mode(&args);

    let source = if args.v4 {
        let Some(ticket) = args.ticket.as_deref() else {
            bail!("--v4 needs --ticket: the v4 host is reached the same way a v2 one is");
        };
        let ticket = nesclient::NestriTicket::decode(ticket).ok_or_else(|| {
            anyhow::anyhow!("that is not a Nestri ticket: it should start with \"nestri:\"")
        })?;
        let codec = match args.codec.as_deref() {
            None | Some("h264") => nesrecon::VideoCodec::H264,
            Some("h265") => nesrecon::VideoCodec::H265,
            Some("av1") => nesrecon::VideoCodec::AV1,
            // Registered in the v4 codec table, but the 2A host refuses a
            // PyroWave profile until v4 PyroWave framing and a v4 decoder
            // exist. Selecting it would only earn a typed refusal and a black
            // window, so it is refused here with the reason.
            Some("pyrowave") => bail!(
                "--v4 cannot use PyroWave: the v4 host refuses that profile until v4 \
                 PyroWave framing exists"
            ),
            Some(other) => bail!("unknown codec `{other}`"),
        };
        let bitrate_kbps = args
            .bitrate_kbps
            .unwrap_or(nesvideo::v4::V4_DEFAULT_BITRATE_KBPS);

        // Discovery is its own connection because a v4 profile is fixed at the
        // handshake; the streaming connection has to greet the host at the
        // chosen window's buffer size. `--list-windows` needs only this half.
        let discovery = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let snapshot =
            discovery.block_on(nesvideo::v4::fetch_catalog(&ticket, codec, bitrate_kbps))?;
        // The streaming connection must not compete with discovery's worker
        // threads or the host's one-client-at-a-time accept loop.
        drop(discovery);

        // Only a settled catalog with no typed refusal is a list. An early
        // close or a deadline must not look like a host with no windows.
        let catalog = nesvideo::v4::catalog_entries(&snapshot)?;

        if args.list_windows {
            if catalog.is_empty() {
                tracing::warn!("the v4 host's window catalog is empty");
            }
            for info in catalog {
                println!("{}", nesvideo::v4::window_line(info));
            }
            return Ok(());
        }

        let selection = presentation(&args, catalog)?;
        match selection {
            V4Presentation::Multi(plan) => {
                let mode = catalog_mode(&args, &plan);
                let planned = plan
                    .windows
                    .iter()
                    .map(|spec| format!("{} ({}x{})", spec.id, spec.width, spec.height))
                    .collect::<Vec<_>>()
                    .join(", ");
                tracing::info!(
                    windows = plan.windows.len(),
                    planned = %planned,
                    "multi-window v4 presentation selected"
                );
                let config = MultiConfig {
                    ticket: ticket.clone(),
                    codec,
                    bitrate_kbps,
                };
                return run_multi(
                    plan,
                    mode,
                    config,
                    stop_signal.clone(),
                    ticket,
                    codec,
                    bitrate_kbps,
                    input_mode,
                );
            }
            V4Presentation::Single(chosen) => {
                match chosen {
                    Some(window) => {
                        let info = catalog
                            .iter()
                            .find(|info| info.id == window)
                            .expect("choose_window returned a catalogued id");
                        tracing::info!(
                            window,
                            width = info.width,
                            height = info.height,
                            title = %info.title,
                            "v4 window selected from the host catalog"
                        );
                    }
                    None if catalog.is_empty() => {
                        tracing::warn!(
                            "the v4 host's window catalog is empty; the window will stay open without a subscription"
                        );
                    }
                    None => {
                        tracing::warn!(
                            "the v4 host's catalog has no primary window; pass --window to select one; the window will stay open without a subscription"
                        );
                    }
                }
                let window_size = chosen.and_then(|window| {
                    catalog
                        .iter()
                        .find(|info| info.id == window)
                        .map(|info| (info.width, info.height))
                });

                nesvideo::Source::V4(nesvideo::v4::V4SessionConfig {
                    ticket,
                    codec,
                    bitrate_kbps,
                    window: chosen,
                    window_explicit: args.window.is_some(),
                    window_size,
                    // The single-window app is the whole run: it owns the one
                    // sink and advertises stereo, as it always did.
                    audio_owner: true,
                })
            }
        }
    } else {
        match (args.ticket, args.from_file) {
            (Some(t), None) => match nesclient::NestriTicket::decode(&t) {
                Some(ticket) => nesvideo::Source::Live { ticket },
                None => bail!("that is not a Nestri ticket: it should start with \"nestri:\""),
            },
            (None, Some(path)) => {
                if !path.exists() {
                    bail!("{} does not exist", path.display());
                }
                nesvideo::Source::File {
                    path,
                    codec: match args.file_codec.as_str() {
                        "h265" => nesrecon::VideoCodec::H265,
                        _ => nesrecon::VideoCodec::H264,
                    },
                    pacing: if args.file_fps == 0 {
                        nesvideo::Pacing::Lockstep
                    } else {
                        nesvideo::Pacing::Realtime(args.file_fps)
                    },
                    looping: args.file_loop,
                }
            }
            // No source named: open the list of hosts on this network.
            (None, None) => nesvideo::Source::Lobby,
            (Some(_), Some(_)) => unreachable!("clap enforces conflicts_with"),
        }
    };

    // Refuse, rather than warn: a run that cannot be compared looks exactly
    // like a run that can until someone computes a metric on it.
    if args.dump_frames.is_some() {
        if args.file_fps != 0 {
            bail!(
                "--dump-frames requires --file-fps 0 (lockstep); at {} fps the render loop drops frames and the dump would have holes",
                args.file_fps
            );
        }
        if args.file_loop {
            bail!("--dump-frames cannot be combined with --file-loop");
        }
    }

    let output_size = match args.output_size.as_deref() {
        None => None,
        Some(spec) => {
            let (w, h) = spec
                .split_once(['x', 'X'])
                .ok_or_else(|| anyhow::anyhow!("--output-size wants WxH, e.g. 1920x1080"))?;
            Some((w.trim().parse::<u32>()?, h.trim().parse::<u32>()?))
        }
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    let _guard = rt.enter();

    let event_loop = winit::event_loop::EventLoop::with_user_event().build()?;
    let mut app = nesvideo::NestriApp::new(
        source,
        stop_signal,
        args.reorder_tolerance,
        nesvideo::EncodeRequest {
            bitrate_kbps: args.bitrate_kbps,
            codec: args.codec.as_deref().map(nesvideo::codec_id),
            depth: args.depth.as_deref().map(nesvideo::depth_id),
            chroma: args.chroma.as_deref().map(|c| {
                if c == "444" {
                    nesprotocol::pyrowave::CHROMA_444
                } else {
                    nesprotocol::pyrowave::CHROMA_420
                }
            }),
        },
    )?;
    if let Some(dir) = args.dump_frames {
        app.set_dump_dir(dir);
    }
    if let Some((w, h)) = output_size {
        app.set_output_size(w, h);
    }
    app.set_input_mode(input_mode);
    app.set_colour_space(match args.colour_space.as_str() {
        "hdr" => nesrecon::ColourSpace::Hdr2100Pq,
        _ => nesrecon::ColourSpace::Sdr709,
    });

    if let Some(spec) = args.passes {
        let mut chain = Vec::new();
        for name in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            match nesrecon::PassType::from_name(name) {
                Some(pt) => chain.push(pt),
                None => bail!("unknown pass `{name}`; known: deblock, easu, cas"),
            }
        }
        app.set_passes(chain);
    }
    for spec in args.pass_param {
        let (lhs, value) = spec
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("--pass-param wants PASS.KEY=VALUE, got `{spec}`"))?;
        let (pass, key) = lhs
            .split_once('.')
            .ok_or_else(|| anyhow::anyhow!("--pass-param wants PASS.KEY=VALUE, got `{spec}`"))?;
        let pt = nesrecon::PassType::from_name(pass.trim())
            .ok_or_else(|| anyhow::anyhow!("unknown pass `{pass}`"))?;
        let v: f64 = value.trim().parse()?;
        app.set_pass_param(pt, key.trim().to_string(), v);
    }
    event_loop.run_app(&mut app)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Args, V4Presentation, catalog_mode, input_mode, presentation};
    use clap::Parser;
    use nesprotocol::v4::control::{CaptureSources, WindowInfo, WindowRole};
    use nesprotocol::v4::ids::WindowId;
    use nesvideo::input::KeyMode;
    use nesvideo::multi::{CatalogMode, WindowSpec};

    fn parsed(argv: &[&str]) -> Args {
        Args::try_parse_from(argv).expect("the arguments parse")
    }

    fn entry(id: WindowId, width: u32, height: u32, primary: bool) -> WindowInfo {
        WindowInfo {
            id,
            title: format!("window {id}"),
            app_id: None,
            role: WindowRole::Regular,
            width,
            height,
            focused: false,
            fullscreen: false,
            primary,
            sources: CaptureSources::COMPOSITOR,
            has_overlays: false,
        }
    }

    fn catalog() -> Vec<WindowInfo> {
        vec![
            entry(1, 1280, 720, false),
            entry(2, 1920, 1080, true),
            entry(3, 800, 600, false),
        ]
    }

    fn spec(id: WindowId, width: u32, height: u32) -> WindowSpec {
        WindowSpec { id, width, height }
    }

    /// No selection flag keeps the single-window app: the host's primary hint
    /// is chosen exactly as it was before multi-window presentation existed.
    #[test]
    fn no_multi_flags_keeps_the_single_window_app() {
        let args = parsed(&["nesvideo", "--v4"]);
        assert_eq!(
            presentation(&args, &catalog()).expect("the catalog is presentable"),
            V4Presentation::Single(Some(2)),
            "no flag presents the host's primary window in the single-window app"
        );

        let explicit = parsed(&["nesvideo", "--v4", "--window", "3"]);
        assert_eq!(
            presentation(&explicit, &catalog()).expect("window 3 is catalogued"),
            V4Presentation::Single(Some(3)),
            "--window also keeps the single-window app"
        );
    }

    /// `--all` is the multi-window app with every catalog window, in catalog
    /// order, and it admits later catalog opens.
    #[test]
    fn all_selects_the_multi_window_app() {
        let args = parsed(&["nesvideo", "--v4", "--all"]);
        let plan = match presentation(&args, &catalog()).expect("the catalog is presentable") {
            V4Presentation::Multi(plan) => plan,
            other => panic!("--all must select the multi-window app, got {other:?}"),
        };

        assert_eq!(
            plan.windows,
            vec![spec(1, 1280, 720), spec(2, 1920, 1080), spec(3, 800, 600),],
            "--all presents the whole catalog in the host's order"
        );
        assert_eq!(
            catalog_mode(&args, &plan),
            CatalogMode::All,
            "--all follows windows the host opens later"
        );
    }

    /// `--windows` is the multi-window app with exactly the named windows, in
    /// the user's order, and it admits no later catalog opens.
    #[test]
    fn an_explicit_window_list_selects_the_multi_window_app() {
        let args = parsed(&["nesvideo", "--v4", "--windows", "3,1"]);
        let plan = match presentation(&args, &catalog()).expect("both windows are catalogued") {
            V4Presentation::Multi(plan) => plan,
            other => panic!("--windows must select the multi-window app, got {other:?}"),
        };

        assert_eq!(
            plan.windows,
            vec![spec(3, 800, 600), spec(1, 1280, 720)],
            "the user's order is kept"
        );
        assert_eq!(
            catalog_mode(&args, &plan),
            CatalogMode::Only([3, 1].into_iter().collect()),
            "--windows admits only the ids it named"
        );
    }

    /// `--list-windows` is a read, not a presentation: it stays on the
    /// single-window path, and `main` prints and returns before any main
    /// window or presenter is created.
    #[test]
    fn list_windows_does_not_start_a_presenter() {
        let args = parsed(&["nesvideo", "--v4", "--list-windows"]);
        assert_eq!(
            presentation(&args, &catalog()).expect("the catalog is presentable"),
            V4Presentation::Single(None),
            "--list-windows never plans a window set"
        );
    }

    /// A multi-window request with no settled catalog is a startup error, not
    /// an empty presentation: `--all` has nothing to plan and must refuse.
    #[test]
    fn a_multi_window_request_with_no_catalog_is_a_startup_error() {
        let args = parsed(&["nesvideo", "--v4", "--all"]);
        let error = presentation(&args, &[]).expect_err("an empty catalog presents nothing");
        assert!(
            error.to_string().contains("catalog is empty"),
            "the refusal names the empty catalog: {error}"
        );
    }

    /// The multi path builds its own renderers and cannot apply the
    /// single-window measurement flags. Accepting one would silently present
    /// defaults, so each is a typed startup refusal before any presenter.
    #[test]
    fn the_multi_path_refuses_single_window_measurement_flags() {
        let cases: &[&[&str]] = &[
            &["nesvideo", "--v4", "--all", "--output-size", "1920x1080"],
            &["nesvideo", "--v4", "--all", "--colour-space", "hdr"],
            &["nesvideo", "--v4", "--all", "--passes", "deblock,easu"],
            &[
                "nesvideo",
                "--v4",
                "--all",
                "--pass-param",
                "cas.sharpness=0.4",
            ],
            &[
                "nesvideo",
                "--v4",
                "--windows",
                "1,2",
                "--output-size",
                "1280x720",
            ],
        ];

        for argv in cases {
            let args = parsed(argv);
            let error = presentation(&args, &catalog())
                .expect_err("the multi path cannot apply a measurement flag");
            assert!(
                error.to_string().contains("--all/--windows"),
                "the refusal names the multi path: {error}"
            );
        }

        // SDR is the multi path's own colour space; naming it explicitly is
        // not a refusal. The single-window path keeps these flags.
        let explicit_sdr = parsed(&["nesvideo", "--v4", "--all", "--colour-space", "sdr"]);
        assert!(matches!(
            presentation(&explicit_sdr, &catalog()),
            Ok(V4Presentation::Multi(_))
        ));
        let single = parsed(&["nesvideo", "--v4", "--output-size", "1920x1080"]);
        assert!(matches!(
            presentation(&single, &catalog()),
            Ok(V4Presentation::Single(Some(2)))
        ));
    }

    /// `--windows`, `--all`, `--window` and `--list-windows` name one
    /// selection each; clap refuses a combination before any connection is
    /// made.
    #[test]
    fn windows_and_all_are_mutually_exclusive_on_the_cli() {
        assert!(Args::try_parse_from(["nesvideo", "--v4", "--windows", "1,2"]).is_ok());
        assert!(Args::try_parse_from(["nesvideo", "--v4", "--all"]).is_ok());

        let listed = Args::try_parse_from(["nesvideo", "--v4", "--windows", "3,1"])
            .expect("a comma-separated id list parses");
        assert_eq!(
            listed.windows,
            Some(vec![3, 1]),
            "the ids keep the order they were written in"
        );

        assert!(
            Args::try_parse_from(["nesvideo", "--v4", "--windows", "1", "--all"]).is_err(),
            "--windows and --all are exclusive"
        );
        assert!(
            Args::try_parse_from(["nesvideo", "--v4", "--windows", "1", "--window", "1"]).is_err(),
            "--windows and --window are exclusive"
        );
        assert!(
            Args::try_parse_from(["nesvideo", "--v4", "--all", "--window", "1"]).is_err(),
            "--all and --window are exclusive"
        );
        assert!(
            Args::try_parse_from(["nesvideo", "--v4", "--windows", "1", "--list-windows"]).is_err(),
            "--windows and --list-windows are exclusive"
        );
        assert!(
            Args::try_parse_from(["nesvideo", "--v4", "--all", "--list-windows"]).is_err(),
            "--all and --list-windows are exclusive"
        );
    }

    /// The input mode is optional and defaults to logical; physical is the
    /// only other accepted spelling, and clap refuses anything else before a
    /// connection is made.
    #[test]
    fn input_mode_defaults_to_logical_and_accepts_physical() {
        let default = parsed(&["nesvideo", "--v4", "--window", "2"]);
        assert_eq!(
            input_mode(&default),
            KeyMode::Logical,
            "absent --input-mode is logical"
        );

        let explicit = parsed(&[
            "nesvideo",
            "--v4",
            "--window",
            "2",
            "--input-mode",
            "logical",
        ]);
        assert_eq!(input_mode(&explicit), KeyMode::Logical);

        let physical = parsed(&[
            "nesvideo",
            "--v4",
            "--window",
            "2",
            "--input-mode",
            "physical",
        ]);
        assert_eq!(input_mode(&physical), KeyMode::Physical);

        assert!(
            Args::try_parse_from(["nesvideo", "--v4", "--window", "2", "--input-mode", "usb"])
                .is_err(),
            "an unknown mode is refused on the CLI"
        );
    }
}
