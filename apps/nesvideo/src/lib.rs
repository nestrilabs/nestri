mod cadence;
mod debug_overlay;
mod dump;
mod file_src;
pub mod input;
mod lobby;
pub mod metrics;
pub mod multi;
mod overlay;
mod signal_probe;
mod stream_colour;
mod ui;
pub mod v4;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::{Mutex, mpsc};

use anyhow::Result;
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, ElementState, KeyEvent, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Fullscreen, Window, WindowId};

use nesrecon::{PresentSurface, Reconstructor};
use overlay::PaintOverlay;

use multi::cursors::RemoteCursors;
use multi::input::{ControlState, InputRoute, MenuAction, PresenceTracker, UiKeyEvent};
use nesprotocol::v4::control::ControlMessage;

/// The app owns the window; `nesrecon` owns the surface built from it and the
/// present call made on it (decision 0039). This is the whole of the seam.
/// Whether one key event should be sent to the game.
///
/// A press goes only while input reaches the game. A release goes only if the
/// matching press did - otherwise a key held before the gate opened would send
/// a release for something the game never saw pressed, and a game that counts
/// presses and releases would drift.
///
/// The gate closing is handled separately, by releasing what is held; this is
/// only about the events that arrive afterwards.
fn should_forward_key(down: bool, gate_open: bool, already_down: bool) -> bool {
    if down { gate_open } else { already_down }
}

/// Map a window position into the committed picture's normalized millionths.
///
/// `picture` is what the session driver published, not the surface: the
/// renderer letterboxes, so the two rectangles differ. `None` means the
/// committed size is not known yet; the caller must drop the pointer event
/// rather than assume the surface is the picture.
fn v4_pointer_position(
    picture: Option<(u32, u32)>,
    surface: (u32, u32),
    position: winit::dpi::PhysicalPosition<f64>,
) -> Option<(u32, u32)> {
    let (width, height) = picture?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(multi::app::normalized_position(
        position,
        surface,
        (width, height),
    ))
}

/// What this client can decode, as the capability message the host reads.
///
/// Probed rather than declared: support varies by codec and by depth on one
/// device, and the cost of being wrong is asymmetric. A missing capability
/// means a worse codec than necessary; a claimed one that does not work means
/// nothing decodes at all.
fn client_capabilities() -> nesprotocol::ClientCaps {
    let mut caps = nesprotocol::ClientCaps::empty();
    for (codec, id) in [
        (nesrecon::VideoCodec::AV1, nesprotocol::CODEC_AV1),
        (nesrecon::VideoCodec::H265, nesprotocol::CODEC_H265),
        (nesrecon::VideoCodec::H264, nesprotocol::CODEC_H264),
    ] {
        for (bits, depth) in [(8u8, nesprotocol::DEPTH_8), (10, nesprotocol::DEPTH_10)] {
            if nesrecon::decodes(codec, bits) {
                caps = caps.with(id, depth);
            }
        }
    }
    // PyroWave when the renderer's device can run nespyro. Negotiation never
    // picks it, so saying this changes nothing unless the overlay or
    // `--codec` asks. Known only once the renderer exists, which is after the
    // first capabilities message; see `send_deferred_pyrowave`.
    if nesrecon::decodes(nesrecon::VideoCodec::PyroWave, 8) {
        caps = caps
            .with(nesprotocol::CODEC_PYROWAVE, nesprotocol::DEPTH_8)
            .with(nesprotocol::CODEC_PYROWAVE, nesprotocol::DEPTH_10);
    }
    caps
}

/// Make a PyroWave request held back until the renderer could say whether
/// this client decodes it.
fn send_deferred_pyrowave(tx: &mpsc::Sender<(u8, Vec<u8>)>, deferred: Option<(Vec<u8>, String)>) {
    let Some((payload, said)) = deferred else {
        return;
    };
    if !nesrecon::decodes(nesrecon::VideoCodec::PyroWave, 8) {
        tracing::warn!("asked for PyroWave, which this client's GPU cannot decode");
        return;
    }
    send_hub_msg(tx, (nesprotocol::MSG_ENCODE_SETTINGS, payload));
    tracing::info!("asked the sender for {said}");
}

/// A capability set as a person reads it: "AV1 8+10, H.265 8+10, H.264 8".
///
/// Shown in the overlay as well as logged, because a session that lands on an
/// unexpected codec is explained entirely by this line.
fn describe_capabilities(caps: nesprotocol::ClientCaps) -> String {
    [
        ("AV1", nesprotocol::CODEC_AV1),
        ("H.265", nesprotocol::CODEC_H265),
        ("H.264", nesprotocol::CODEC_H264),
        ("PyroWave", nesprotocol::CODEC_PYROWAVE),
    ]
    .into_iter()
    .map(|(name, id)| {
        let depths = match (
            caps.supports(id, nesprotocol::DEPTH_8),
            caps.supports(id, nesprotocol::DEPTH_10),
        ) {
            (true, true) => "8+10",
            (true, false) => "8",
            (false, true) => "10",
            (false, false) => "no",
        };
        std::format!("{name} {depths}")
    })
    .collect::<Vec<_>>()
    .join(", ")
}

/// How long the client will sit without redrawing when no frame arrives.
///
/// Not a frame rate: a floor. Rendering is driven by frames landing, so this
/// only decides how stale the window may get when none do -- a stalled stream,
/// a paused game, a session that has not started. It still has to repaint
/// often enough that the stats bar keeps counting and a resize is noticed,
/// because a window that stops repainting during a stall looks like a client
/// that has crashed, which is the opposite of what the stats bar is for.
use std::time::{Duration, Instant};
use winit::event_loop::ControlFlow;

const IDLE_REDRAW: Duration = Duration::from_millis(66);

/// The same floor while the full overlay has the input.
///
/// Sixty-six milliseconds is fine for reading a number and miserable for
/// dragging a panel, and the person doing the dragging is by definition not
/// watching the game.
const OVERLAY_REDRAW: Duration = Duration::from_millis(16);

/// How long the controller's Home button is held before the hold-to-leave
/// banner shows. Shorter holds are presses, and reach the game as presses.
const HOME_HOLD_SHOWN: Duration = Duration::from_millis(300);

/// How long it is held to leave the session.
const HOME_HOLD_LEAVES: Duration = Duration::from_millis(1500);

/// How much larger than the compositor's scale the overlay is drawn.
///
/// The compositor's factor is the person's own choice and is always applied;
/// this goes on top of it. At a factor of one on a 4K panel, text sized for
/// reading at a glance comes out too small to read at one, and the stats bar
/// exists to be read at one. `NESTRI_OVERLAY_SCALE` replaces it.
const OVERLAY_SCALE: f64 = 1.25;

fn overlay_scale_from_env() -> f64 {
    std::env::var("NESTRI_OVERLAY_SCALE")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(OVERLAY_SCALE)
}

/// Wheel units per line of scroll.
///
/// The wire carries wheel units and X11 reports lines, so something has to
/// convert. Twelve is what a wheel click has always been worth here; the value
/// is unchanged, only where it is applied — it now multiplies the delta before
/// the delta is rounded, rather than after.
const LINES_TO_WHEEL_UNITS: f32 = 12.0;

pub(crate) struct WinitSurface(pub(crate) Arc<Window>);

impl raw_window_handle::HasDisplayHandle for WinitSurface {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        self.0.display_handle()
    }
}
impl raw_window_handle::HasWindowHandle for WinitSurface {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        self.0.window_handle()
    }
}
impl PresentSurface for WinitSurface {
    fn size(&self) -> (u32, u32) {
        let s = self.0.inner_size();
        (s.width, s.height)
    }
    fn pre_present_notify(&self) {
        // Deliberately not forwarded. On Wayland winit's `pre_present_notify`
        // files a `wl_surface.frame` request and then withholds every
        // `RedrawRequested` until the compositor answers it. This client is
        // not paced by that answer -- decoded frames and the idle floor wake
        // the loop -- and a compositor that never answers (a surface that
        // lost and regained focus) leaves the loop parked in `poll` with
        // nothing able to wake it, which looked like a frozen window while the
        // decoder carried on dropping every frame at the hand-off.
    }
    fn request_redraw(&self) {
        self.0.request_redraw();
    }
}

fn codec_label(c: nesrecon::VideoCodec) -> &'static str {
    match c {
        nesrecon::VideoCodec::H264 => "h264",
        nesrecon::VideoCodec::H265 => "h265",
        nesrecon::VideoCodec::AV1 => "av1",
        nesrecon::VideoCodec::PyroWave => "pyrowave",
    }
}

fn sha256_hex(data: &[u8]) -> String {
    nesclient::sha256::hex(data)
}

pub use file_src::Pacing;
pub use nesclient::DEFAULT_REORDER_TOLERANCE;

/// Where frames come from.
///
/// Two sources, and the distinction is methodological rather than convenient: a
/// live session is not a repeatable input, so per decision 0038 a comparison run
/// against one cannot gate anything. `File` is what a measurement uses.
pub enum Source {
    Live {
        ticket: nesclient::NestriTicket,
    },
    /// The v4 wire: one window, one client, the v4 transport.
    ///
    /// Deliberately a separate source rather than a flag threaded through
    /// `Live`: the v2 receiver and the v4 driver share the window, the surface
    /// and the decoder, and nothing else.
    V4(v4::V4SessionConfig),
    /// No source yet: the hosts on this network, and a ticket from one of
    /// them once a game is picked. See `lobby.rs`.
    Lobby,
    File {
        path: std::path::PathBuf,
        codec: nesrecon::VideoCodec,
        pacing: Pacing,
        looping: bool,
    },
}

/// Hand one encoded input event to the network task.
///
/// Never blocks, by design. This channel is only drained once a session is
/// connected, so a blocking send here wedges the window the instant the pointer
/// is captured and mouse motion starts arriving — the buffer fills in a fraction
/// of a second and the whole UI stops on a full channel with nothing on the far
/// end to drain it. Input is real-time: an event that cannot be sent right now is
/// worth less than a window that still responds.
fn send_input(tx: &mpsc::Sender<Vec<u8>>, buf: Vec<u8>) {
    let _ = tx.try_send(buf);
}

/// Same, for the channel whose messages carry their own type.
fn send_hub_msg(tx: &mpsc::Sender<(u8, Vec<u8>)>, msg: (u8, Vec<u8>)) {
    let _ = tx.try_send(msg);
}

pub struct NestriApp {
    _runtime: tokio::runtime::Handle,

    ui_input: ui::Input,
    ui_memory: ui::Memory,
    /// Multiplies the window's scale factor for the overlay. See `OVERLAY_SCALE`.
    overlay_scale: f64,
    overlay: Option<debug_overlay::DebugOverlay>,
    paint_overlay: Option<PaintOverlay>,

    iroh_handle: Option<nesclient::ReceiveHandle>,
    /// The v4 transport task, when `--v4` is in use. Distinct from
    /// `iroh_handle`, which is the v2 receiver; only one is ever set.
    v4_handle: Option<v4::V4SessionHandle>,
    /// This client's side of the selected window's control handoff, when the
    /// v4 path has a selected window. It is the same [`multi::input::ControlUi`]
    /// a multi-window presenter owns: viewer by default, a local menu, and the
    /// only thing that decides whether a key or pointer event is sent.
    v4_control: Option<multi::input::ControlUi>,
    /// Host control frames for the single v4 session, in arrival order.
    /// Drained in `about_to_wait`; the driver never applies a grant.
    v4_control_events: Option<mpsc::Receiver<nesprotocol::v4::control::ControlMessage>>,
    /// How a controller's keys are expressed: the client's layout (logical,
    /// the default) or physical USB HID positions. The single window's
    /// `ControlUi` receives it on creation; the multi-window app owns the same
    /// choice itself.
    input_mode: input::KeyMode,
    /// This client's own pointer presence: coalesced motion, held buttons and
    /// the same send rate a presenter uses. Presence is sent for a viewer too:
    /// it is display, not input.
    v4_presence: PresenceTracker,
    /// Every other viewer's pointer for the selected window, drawn in the
    /// picture rect. The map is independent of the local H toggle.
    v4_cursors: RemoteCursors,
    audio_decode_handle: Option<nesclient::AudioDecodeHandle>,
    // Declared before `renderer` so it drops (joining the decode thread and
    // freeing GPU resources) before the renderer destroys the shared device.
    video_decode_handle: Option<nesrecon::VideoDecodeHandle>,

    renderer: Option<Reconstructor>,
    /// The app owns the window; `nesrecon` owns the surface built from it.
    window: Option<Arc<Window>>,
    input_tx: Option<mpsc::Sender<Vec<u8>>>,
    /// The controllers on this machine, while a live session has somewhere to
    /// send them.
    gamepads: Option<nesclient::Gamepads>,
    /// Whether the window has focus, which controllers need and the keyboard
    /// gets from the pointer lock instead.
    window_focused: bool,
    stop_signal: Arc<AtomicBool>,
    source: Option<Source>,
    file_source: Option<file_src::FileSource>,
    /// When the file source first reported everything sent, for the end-of-run
    /// grace period.
    input_done_at: Option<std::time::Instant>,
    /// Set by `--dump-frames`. Owns the output directory and the sidecar.
    dump_dir: Option<std::path::PathBuf>,
    dumper: Option<dump::FrameDumper>,
    signal_probe: signal_probe::SignalProbe,
    stream_colour: stream_colour::StreamColour,
    /// Set by `--passes`: the exact chain to build, replacing the default.
    passes: Option<Vec<nesrecon::PassType>>,
    /// Set by `--pass-param`, applied after the chain is built.
    pass_params: Vec<(nesrecon::PassType, String, f64)>,
    colour_space: nesrecon::ColourSpace,
    /// Last codec pushed to the reconstruction, so a change is noticed once.
    applied_codec: Option<nesrecon::VideoCodec>,
    /// Set by `--output-size`. The reconstruction writes at surface size, so
    /// the window size *is* the output resolution being measured.
    output_size: Option<(u32, u32)>,
    /// Frames the renderer has presented. Lockstep pacing waits on this.
    rendered_count: Arc<AtomicU64>,
    pointer_locked: bool,
    /// Linux keycodes the game has been told are down and not yet up.
    ///
    /// Tracked so they can be released when input stops reaching the game.
    /// Without that, alt-tabbing while holding a key leaves the game holding
    /// it forever -- the release happens in a window that is no longer
    /// forwarding, so it is never sent at all.
    keys_down: std::collections::HashSet<u16>,
    /// Mouse buttons the game has been told are down, for the same reason.
    buttons_down: std::collections::HashSet<u8>,
    /// Whether keys reached the game last time it was checked, so the moment
    /// they stop can be noticed and acted on.
    keys_reached_game: bool,
    /// Scroll not yet whole enough to send, kept between events.
    ///
    /// X11 reports smooth scrolling as a *fractional* line delta, so a slow
    /// two-finger drag on a touchpad arrives as a long run of values well under
    /// one line. Truncating each to an integer on its own turns every one of
    /// them into zero and the gesture never happens at all, while a wheel —
    /// which reports exactly one line per click — works and hides it. Carrying
    /// the remainder is what lets many small deltas add up to a scroll instead
    /// of being individually rounded away.
    scroll_remainder: (f32, f32),
    ctrl_held: bool,
    shift_held: bool,
    alt_held: bool,
    was_locked_before_alt: bool,
    push_ts_ns: Arc<AtomicU64>,
    hub_msg_tx: Option<mpsc::Sender<(u8, Vec<u8>)>>,
    /// When the last frame was actually drawn, for the idle floor.
    last_redraw: Option<Instant>,
    /// What this machine decodes, as last told to the host. Probed again only
    /// when the answer can have changed: the renderer's device coming up, or
    /// a decoder failing to build. The probe opens a VA-API display per codec
    /// and depth, which is cheap but not free.
    decode_support: Option<String>,
    /// The capabilities the host was last told, so a probe that finds nothing
    /// new sends nothing.
    announced_caps: Option<nesprotocol::ClientCaps>,
    control_mode_tx: Option<mpsc::Sender<Vec<u8>>>,
    reorder_tolerance: usize,
    /// What to ask the sender for on connect.
    encode_request: EncodeRequest,

    // Shared stats from iroh thread
    stream_codec: Arc<Mutex<Option<String>>>,
    stream_dims: Arc<Mutex<(u32, u32)>>,
    pipeline_stats: Arc<Mutex<nesprotocol::stats::PipelineStats>>,
    /// What the receiver measured about the video it took in.
    ///
    /// This used to be a handle to the reassembler's own stats that nothing
    /// ever set -- the line assigning it referred to a field the receive handle
    /// does not have, so it was commented out and the overlay block reading it
    /// has been dead ever since. The handle does publish these, so this takes
    /// them from where they actually are.
    video_rx_stats: Option<Arc<Mutex<nesclient::VideoRxStats>>>,

    /// How long each decoded frame actually stayed on screen. See
    /// [`cadence::Cadence`] — the only counter here that can see a hitch,
    /// because every other one is a rate.
    cadence: cadence::Cadence,
    /// The host list, when nesvideo was started without a source. Kept for
    /// the whole run: a session started from it comes back to it.
    lobby: Option<lobby::Lobby>,
}
impl NestriApp {
    pub fn new(
        source: Source,
        stop_signal: Arc<AtomicBool>,
        reorder_tolerance: usize,
        encode_request: EncodeRequest,
    ) -> Result<Self> {
        Ok(Self {
            _runtime: tokio::runtime::Handle::current(),

            renderer: None,
            window: None,
            cadence: cadence::Cadence::default(),

            ui_input: ui::Input::default(),
            ui_memory: ui::Memory::default(),
            overlay_scale: overlay_scale_from_env(),
            overlay: None,
            paint_overlay: None,

            iroh_handle: None,
            v4_handle: None,
            v4_control: None,
            v4_control_events: None,
            input_mode: input::KeyMode::Logical,
            v4_presence: PresenceTracker::new(),
            v4_cursors: RemoteCursors::new(),
            audio_decode_handle: None,
            video_decode_handle: None,
            input_tx: None,
            gamepads: None,
            // Until told otherwise. A window created without a focus event
            // would otherwise never let a controller through at all.
            window_focused: true,
            stop_signal,
            source: Some(source),
            file_source: None,
            input_done_at: None,
            dump_dir: None,
            dumper: None,
            signal_probe: signal_probe::SignalProbe::from_env(),
            stream_colour: stream_colour::StreamColour::default(),
            passes: None,
            pass_params: Vec::new(),
            colour_space: nesrecon::ColourSpace::default(),
            applied_codec: None,
            output_size: None,
            rendered_count: Arc::new(AtomicU64::new(0)),
            pointer_locked: false,
            keys_down: std::collections::HashSet::new(),
            buttons_down: std::collections::HashSet::new(),
            keys_reached_game: false,
            scroll_remainder: (0.0, 0.0),
            ctrl_held: false,
            shift_held: false,
            alt_held: false,
            was_locked_before_alt: false,
            push_ts_ns: Arc::new(AtomicU64::new(0)),
            hub_msg_tx: None,
            last_redraw: None,
            decode_support: None,
            announced_caps: None,
            control_mode_tx: None,
            reorder_tolerance,
            encode_request,
            stream_codec: Arc::new(Mutex::new(None)),
            stream_dims: Arc::new(Mutex::new((0, 0))),
            pipeline_stats: Arc::new(Mutex::new(nesprotocol::stats::PipelineStats::default())),
            video_rx_stats: None,
            lobby: None,
        })
    }

    /// Enable frame dumping into `dir`. Only valid with a file source under
    /// lockstep pacing; `main` enforces that, because a dump taken at a fixed
    /// frame rate has holes in it and holes make every metric meaningless.
    pub fn set_dump_dir(&mut self, dir: std::path::PathBuf) {
        self.dump_dir = Some(dir);
    }

    /// How a controller's keys are expressed.
    ///
    /// The mode applies from the next mapped event; a held key is released in
    /// the mode it was pressed in. It can be set before or after the v4 session
    /// starts: an existing `ControlUi` is updated here, and a later one is
    /// created with this mode. It changes no lease and no subscription.
    pub fn set_input_mode(&mut self, mode: input::KeyMode) {
        self.input_mode = mode;
        if let Some(control) = self.v4_control.as_mut() {
            control.set_mode(mode);
        }
    }

    /// Replace the default chain with exactly these passes, in this order.
    pub fn set_passes(&mut self, passes: Vec<nesrecon::PassType>) {
        self.passes = Some(passes);
    }

    /// Override one pass parameter. Applied to every instance of that pass type.
    pub fn set_pass_param(&mut self, pass: nesrecon::PassType, key: String, value: f64) {
        self.pass_params.push((pass, key, value));
    }

    /// Whether keystrokes should reach the game.
    ///
    /// Only while the pointer is locked to it, which is the same condition
    /// mouse motion already used and the one a person actually means by
    /// "playing"; and not while the overlay is up, where the keyboard belongs
    /// to it rather than to the game behind it.
    ///
    /// Alt is deliberately *not* part of this. It was, on the reasoning that
    /// alt is held to reach the overlay or to leave the window -- but plenty
    /// of games bind it, and swallowing it makes those games unplayable to fix
    /// a problem that only exists at the moment focus is lost. Losing focus is
    /// what releases the keys instead.
    fn keys_reach_game(&self) -> bool {
        self.pointer_locked && !self.overlay_takes_input()
    }

    /// Whether controllers should reach the game.
    ///
    /// Not tied to the pointer lock the way keys are: someone playing with a
    /// controller has no reason to capture the mouse, and making them would
    /// make the controller useless until they did. Focus is the condition
    /// instead -- a controller in hand while another window is in front is
    /// not someone playing -- and the overlay, which owns input while it is up.
    fn pads_reach_game(&self) -> bool {
        self.window_focused && !self.overlay_takes_input()
    }

    /// Whether the overlay currently owns the keyboard and the pointer.
    ///
    /// Only the full overlay does. The stats bar is drawn over a session that
    /// is still being played, which is the whole point of it.
    ///
    /// The host list counts too: while it is up there is no game to give
    /// anything to, and the pointer and keys are its.
    fn overlay_takes_input(&self) -> bool {
        self.lobby_showing() || self.overlay.as_ref().is_some_and(|o| o.mode.takes_input())
    }

    /// Whether the host list is on screen: there is one, and no session.
    fn lobby_showing(&self) -> bool {
        self.lobby.is_some() && self.video_decode_handle.is_none()
    }

    /// Whether the session on screen came from the host list, and so can be
    /// left back to it.
    fn can_leave(&self) -> bool {
        self.lobby.is_some() && self.video_decode_handle.is_some()
    }

    /// End this client's side of the session and go back to the host list.
    ///
    /// The box keeps running on the host -- it is listed there to resume --
    /// so this only takes down what is here: the receiver, the decoder, the
    /// sound and the controllers. Everything the game was told is held is
    /// released first, while there is still a connection to say it on.
    fn leave_session(&mut self) {
        self.leave_session_saying(None);
    }

    /// [`Self::leave_session`], with a line for the host page to show.
    fn leave_session_saying(&mut self, notice: Option<String>) {
        if !self.can_leave() {
            return;
        }
        tracing::info!("leaving the session; the game keeps running on the host");
        self.release_held_keys();
        self.release_held_buttons();
        // Dropping the controllers tells the host each one is at rest, so a
        // Home button held to get here is not left held there.
        self.gamepads = None;
        if let Some(h) = self.iroh_handle.take() {
            h.stop();
        }
        if let Some(d) = self.audio_decode_handle.take() {
            d.stop();
        }
        // Pictures back before the decoder that owns them goes.
        if let Some(r) = self.renderer.as_mut() {
            r.release_decoded_pictures();
            r.cursor_state = Arc::new(Mutex::new(nesrecon::CursorState::default()));
        }
        if let Some(d) = self.video_decode_handle.take() {
            d.stop();
        }
        self.input_tx = None;
        self.hub_msg_tx = None;
        self.control_mode_tx = None;
        self.video_rx_stats = None;
        self.applied_codec = None;
        self.keys_reached_game = false;
        *self.stream_codec.blocking_lock() = None;
        if let Some(o) = self.overlay.as_mut() {
            o.can_leave = false;
        }
        if let Some(window) = self.window.clone()
            && self.pointer_locked
        {
            let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
            window.set_cursor_visible(true);
            self.pointer_locked = false;
        }
        if let Some(lobby) = self.lobby.as_mut() {
            lobby.back_to_host(notice);
        }
    }

    /// Notice the gate closing, and tell the game to let go of everything it
    /// is still holding.
    ///
    /// Called once per frame rather than from each of the several places that
    /// can close it -- losing focus, holding alt, opening the overlay,
    /// unlocking the pointer -- because one of those is easy to add later and
    /// forget.
    fn update_key_gate(&mut self) {
        if let Some(gamepads) = &self.gamepads {
            gamepads.set_gate(self.pads_reach_game());
        }
        let reaches = self.keys_reach_game();
        if reaches == self.keys_reached_game {
            return;
        }
        self.keys_reached_game = reaches;
        if !reaches {
            self.release_held_keys();
            self.release_held_buttons();
        }
    }

    /// Release every key the game still thinks is down.
    fn release_held_keys(&mut self) {
        let held = std::mem::take(&mut self.keys_down);
        let Some(ref tx) = self.input_tx else {
            return;
        };
        for code in held {
            let mut buf = Vec::with_capacity(4);
            nesprotocol::input::encode_key_event(&mut buf, false, code);
            send_input(tx, buf);
        }
    }

    /// Whether clicks and the wheel should reach the game.
    ///
    /// Not while the full overlay is up: the pointer is released to it, and a
    /// click on a panel is not a click in the game behind it.
    fn pointer_reaches_game(&self) -> bool {
        !self.overlay_takes_input()
    }

    /// Release every mouse button the game still thinks is down. A drag
    /// under way when the overlay opens would otherwise never end.
    fn release_held_buttons(&mut self) {
        let held = std::mem::take(&mut self.buttons_down);
        let Some(ref tx) = self.input_tx else {
            return;
        };
        for btn in held {
            let mut buf = Vec::with_capacity(3);
            nesprotocol::input::encode_mouse_button(&mut buf, btn, false);
            send_input(tx, buf);
        }
    }

    /// Set how the stream's YUV samples are read.
    ///
    /// Full-range BT.709 unless told otherwise. There is no limited-range or
    /// BT.601 option here on purpose: nothing upstream produces either, and
    /// every colour bug this path has had came from a knob that could be set
    /// wrong.
    pub fn set_colour_space(&mut self, colour_space: nesrecon::ColourSpace) {
        self.colour_space = colour_space;
    }

    /// Force an exact output resolution instead of going fullscreen.
    ///
    /// Every pass is created at surface size, so this is the `1080p` in
    /// "540p reconstructed to 1080p". Two runs compared against each other must
    /// have used the same value, and `run.json` records what was actually
    /// obtained so a metric pass can refuse a mismatch rather than resample.
    pub fn set_output_size(&mut self, w: u32, h: u32) {
        self.output_size = Some((w, h));
    }

    /// Make the window and the renderer on it, with nothing streaming yet.
    ///
    /// Separate from [`Self::start_session`] because the overview runs in this
    /// same window before any session exists, and between two of them.
    fn open_window(&mut self, event_loop: &ActiveEventLoop) {
        let attrs = Window::default_attributes().with_title("Nestri Stream");
        let attrs = match self.output_size {
            Some((w, h)) => attrs
                .with_inner_size(winit::dpi::PhysicalSize::new(w, h))
                .with_resizable(false),
            None => attrs.with_fullscreen(Some(Fullscreen::Borderless(None))),
        };
        let window = Arc::new(event_loop.create_window(attrs).unwrap());

        // ── Vulkan renderer ───────────────────────────────────────────────
        // Created before the video decoder so the decoder can share its device.
        let surface: Arc<dyn PresentSurface> = Arc::new(WinitSurface(window.clone()));
        // A cursor of its own until a session hands over the host's.
        let cursor_state = Arc::new(Mutex::new(nesrecon::CursorState::default()));
        let mut renderer = Reconstructor::new(surface, cursor_state).expect("reconstructor create");
        let paint_overlay = PaintOverlay::new();

        // A measurement run states its own chain. Interactive runs keep the
        // default and the overlay's toggle.
        renderer.set_colour_space(self.colour_space);

        if let Some(ref chain) = self.passes {
            renderer.postprocess.clear_passes();
            for pt in chain {
                renderer.postprocess.add_pass(*pt);
            }
        }
        for (pt, key, value) in &self.pass_params {
            let indices: Vec<usize> = renderer
                .postprocess
                .configs()
                .iter()
                .enumerate()
                .filter(|(_, c)| c.pass_type == *pt)
                .map(|(i, _)| i)
                .collect();
            if indices.is_empty() {
                tracing::warn!(
                    "--pass-param for {} but that pass is not in the chain",
                    pt.name()
                );
            }
            for i in indices {
                renderer.postprocess.set_param(i, key, *value);
            }
        }
        // Dumping is pointless with the chain switched off, and the chain is off
        // by default because interactive runs toggle it from the overlay.
        if self.dump_dir.is_some() {
            renderer.postprocess.stack_enabled = true;
        }

        self.renderer = Some(renderer);
        self.paint_overlay = Some(paint_overlay);
        self.window = Some(window);
        self.overlay = Some(debug_overlay::DebugOverlay::new());
    }

    /// Start streaming from `source` in the open window.
    fn start_session(&mut self, source: Source) {
        // The v4 path is a different transport over the same window, surface
        // and decoder. It builds its own decode channel and returns, so none of
        // the v2 receiver, audio or input setup below runs for it.
        if matches!(source, Source::V4(_)) {
            let Source::V4(config) = source else {
                unreachable!("checked just above")
            };
            // IME commits are input for the presented window. Without this the
            // window never receives an `Ime` event at all.
            if let Some(window) = &self.window {
                window.set_ime_allowed(true);
            }
            // The selected window is the presenter's remote id; input and the
            // lease are addressed to it. A session with no window has nothing
            // to address, so it stays a picture with no input state. The
            // CLI-selected key mode is applied here, where the `ControlUi` is
            // made.
            let mut control = v4::single_window_control(&config);
            if let Some(control) = control.as_mut() {
                control.set_mode(self.input_mode);
            }
            match v4::spawn_v4_session(config, self) {
                Ok(control_events) => {
                    self.v4_control = control;
                    self.v4_control_events = Some(control_events);
                    self.v4_presence = PresenceTracker::new();
                    self.v4_cursors = RemoteCursors::new();
                    // The driver publishes the window it actually selected; a
                    // followed primary or an empty catalog can differ from the
                    // launch-time choice.
                    self.v4_sync_control_window();
                }
                Err(error) => {
                    tracing::error!("v4 session: {error:#}");
                    self.stop_signal.store(true, Ordering::SeqCst);
                }
            }
            return;
        }
        let Some(window) = self.window.clone() else {
            return;
        };
        // Keyframe requests. A live session's go to its host and replace this;
        // a file has nobody to ask, so these go nowhere.
        let mut idr_tx = mpsc::channel::<()>(1).0;

        // iroh to decoders
        // Set by the file-source branch below, spawned once the decoder exists.
        let mut pending_file_source: Option<(
            std::path::PathBuf,
            nesrecon::VideoCodec,
            file_src::Pacing,
            bool,
            tokio::sync::mpsc::Sender<(Vec<u8>, nesrecon::VideoCodec)>,
        )> = None;

        // Depth against a burst, not against a frame
        let (encoded_video_tx, encoded_video_rx) =
            mpsc::channel::<(Vec<u8>, nesrecon::VideoCodec)>(64);
        let (encoded_audio_tx, encoded_audio_rx) = mpsc::channel::<Vec<u8>>(128);

        // Spawn the audio decode thread. A machine with no sound device still
        // gets a picture.
        let audio_decode_handle = match nesclient::spawn_audio_decode(encoded_audio_rx) {
            Ok(handle) => Some(handle),
            Err(e) => {
                tracing::warn!("no audio: {e}");
                None
            }
        };

        // ── The source: a live session, or a file ─────────────────────────
        //
        // A file source has no transport, no input channel and no cursor, so
        // everything downstream has to tolerate their absence. That is the point:
        // a measurement run should not depend on a network being there.
        // A PyroWave request made on the command line, held until the renderer
        // can say whether this client decodes PyroWave at all.
        let mut pyrowave_request: Option<(Vec<u8>, String)> = None;
        let (input_tx, cursor_state) = match source {
            // Not a stream: the host list is opened by `resumed`, and a
            // session is only ever started from it with a ticket.
            Source::Lobby => return,
            // Handled above, before any v2 setup ran.
            Source::V4(_) => return,
            Source::Live { ticket } => {
                let mut iroh_handle = nesclient::spawn_receiver(
                    ticket,
                    encoded_video_tx,
                    encoded_audio_tx,
                    self.stream_codec.clone(),
                    self.stream_dims.clone(),
                    self.push_ts_ns.clone(),
                    self.reorder_tolerance,
                )
                .expect("iroh receive");
                idr_tx = iroh_handle.idr_sender.clone();
                self.pipeline_stats = iroh_handle.pipeline_stats.clone();

                let input_tx = iroh_handle.input_sender.clone();
                // Taken rather than cloned: the feedback has one reader, and
                // it is the thread that owns the controllers.
                if let Some(feedback) = iroh_handle.gamepad_feedback.take() {
                    self.gamepads = nesclient::Gamepads::spawn(
                        iroh_handle.gamepad_sender.clone(),
                        feedback,
                        None,
                    );
                }
                let cursor_state = iroh_handle.cursor_state.clone();
                self.video_rx_stats = Some(iroh_handle.video_rx_stats.clone());
                self.hub_msg_tx = Some(iroh_handle.hub_msg_sender.clone());
                self.control_mode_tx = Some(iroh_handle.control_mode_sender.clone());

                // Ask for the bitrate before anything has been decoded. The
                // request travels on the input stream, which is reliable and
                // independent of the media flow, so it arrives even when the
                // path is already too congested to carry a single decodable
                // frame — which is exactly the case it exists for.
                // Said before anything is decoded, and before the host has
                // sent a picture: a host that picks a codec this client cannot
                // decode produces a black screen and no error, and reacting to
                // the first frame would already be too late to prevent one.
                self.announced_caps = None;
                self.restate_capabilities();

                // A PyroWave request waits for the capabilities that name it;
                // see `send_deferred_pyrowave`.
                if self.encode_request.codec == Some(nesprotocol::CODEC_PYROWAVE) {
                    pyrowave_request = self.encode_request.payload();
                } else if let Some((payload, said)) = self.encode_request.payload() {
                    send_hub_msg(
                        &iroh_handle.hub_msg_sender,
                        (nesprotocol::MSG_ENCODE_SETTINGS, payload),
                    );
                    tracing::info!("asked the sender for {said}");
                }
                self.iroh_handle = Some(iroh_handle);
                (input_tx, cursor_state)
            }
            Source::File {
                path,
                codec,
                pacing,
                looping,
            } => {
                // The overlay reads this to label the stream; it is a display
                // string, not the decoder's codec.
                *self.stream_codec.blocking_lock() = Some(
                    match codec {
                        nesrecon::VideoCodec::H264 => "h264 (file)",
                        nesrecon::VideoCodec::H265 => "h265 (file)",
                        nesrecon::VideoCodec::AV1 => "av1 (file)",
                        nesrecon::VideoCodec::PyroWave => "pyrowave (file)",
                    }
                    .to_string(),
                );
                if let Some(dir) = self.dump_dir.clone() {
                    match dump::FrameDumper::new(&dir, &path, codec_label(codec)) {
                        Ok(mut d) => {
                            // Hashing the input is what makes the sidecar
                            // provenance rather than a note: two runs claiming
                            // the same corpus can be checked, not trusted.
                            match std::fs::read(&path).map(|b| sha256_hex(&b)) {
                                Ok(h) => d.set_input_hash(h),
                                Err(e) => tracing::warn!("could not hash input: {e}"),
                            }
                            self.dumper = Some(d);
                        }
                        Err(e) => panic!("--dump-frames {}: {e}", dir.display()),
                    }
                }
                // Deferred rather than spawned here: lockstep pacing waits on
                // the decoder's own counters, and the decoder does not exist
                // until the renderer has been built and can offer it a device.
                pending_file_source = Some((path, codec, pacing, looping, encoded_video_tx));
                (None, Arc::new(Mutex::new(nesrecon::CursorState::default())))
            }
        };

        // Spawn video decode, sharing the renderer's device when it can decode.
        // Lossless only where something is guaranteed to be consuming and a
        // lost frame would invalidate the run: a file replayed in lockstep for
        // a dump. A live session keeps newest-wins, where a dropped frame is
        // the right answer under load.
        let delivery = match pending_file_source {
            Some((_, _, file_src::Pacing::Lockstep, _, _)) => nesrecon::Delivery::Lossless,
            _ => nesrecon::Delivery::Newest,
        };
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        renderer.cursor_state = cursor_state;
        let video_decode_handle = nesrecon::spawn_video_decode(
            encoded_video_rx,
            idr_tx.clone(),
            renderer.shared_decode_device(),
            delivery,
        )
        .expect("spawn video decode");

        // A decoded frame landing is what asks for a redraw, which is what
        // stops the loop redrawing the same picture hundreds of times a
        // second. `request_redraw` may be called from any thread, and the
        // decode thread is the one that knows there is something new to show.
        {
            let window = window.clone();
            let _ = video_decode_handle
                .frame_rx
                .waker()
                .set(Box::new(move || window.request_redraw()));
        }

        if let Some((path, codec, pacing, looping, tx)) = pending_file_source {
            let fs = file_src::spawn_file_source(
                &path,
                codec,
                pacing,
                looping,
                tx,
                self.rendered_count.clone(),
                video_decode_handle.units_consumed.clone(),
                video_decode_handle.frame_counts.clone(),
            )
            .expect("file source");
            self.file_source = Some(fs);
        }

        self.audio_decode_handle = audio_decode_handle;
        self.video_decode_handle = Some(video_decode_handle);
        self.input_tx = input_tx;

        // The first capabilities message went out at connect, before there
        // was a device to ask, so it named neither PyroWave nor Vulkan Video
        // decode. A client with no VA-API, which is every Windows client,
        // offered nothing at all and was sent whatever the host liked best.
        self.restate_capabilities();
        if let Some(ref tx) = self.hub_msg_tx {
            send_deferred_pyrowave(tx, pyrowave_request.take());
        }
    }

    /// Probe what this client decodes and tell the host if that differs from
    /// what it was last told.
    ///
    /// Saying the same thing twice would be harmless, since the host
    /// renegotiates only when the joint set changes. It is skipped so the log
    /// has one line per real change.
    fn restate_capabilities(&mut self) {
        let caps = client_capabilities();
        if self.announced_caps == Some(caps) {
            return;
        }
        self.announced_caps = Some(caps);
        self.decode_support = Some(describe_capabilities(caps));
        tracing::info!("this client decodes {}", describe_capabilities(caps));
        if let Some(ref tx) = self.hub_msg_tx {
            let mut payload = Vec::with_capacity(3);
            nesprotocol::encode_client_caps(&mut payload, caps);
            send_hub_msg(tx, (nesprotocol::MSG_CLIENT_CAPS, payload));
        }
    }

    /// Queue one command on the single v4 session, if it is still open.
    fn v4_send(&mut self, command: v4::SessionCommand) -> bool {
        self.v4_handle
            .as_ref()
            .is_some_and(|handle| handle.send_command(command))
    }

    /// The committed picture size, published by the session driver.
    ///
    /// `None` is unknown. The surface is not a substitute: the renderer
    /// letterboxes the picture, and mapping against the surface would put a
    /// pointer in the wrong place. Pointer input is dropped until this is Some.
    fn v4_picture(&self) -> Option<(u32, u32)> {
        self.v4_handle
            .as_ref()
            .and_then(|handle| handle.picture_size())
    }

    /// Send the coalesced presence when the rate allows, or when forced.
    fn flush_v4_presence(&mut self, force: bool) {
        let Some(presence) = self.v4_presence.take_due(force, Instant::now()) else {
            return;
        };
        if !self.v4_send(v4::SessionCommand::Control(ControlMessage::CursorPresence(
            presence,
        ))) {
            tracing::warn!(
                window = presence.window,
                "session command queue closed; dropping a presence update"
            );
        }
    }

    /// Queue a batch in order. A closed queue is the session ending; the rest
    /// are dropped rather than retried, exactly as the multi path does.
    fn v4_send_all(&mut self, commands: Vec<v4::SessionCommand>) {
        for command in commands {
            self.v4_send(command);
        }
    }

    /// Queue the selected window's final releases and end the session.
    ///
    /// Held keys and buttons go first, then one `ControlReleased`, then
    /// `Finish`, all on the ordered command queue. The queue is filled before
    /// the stop flag is set: a driver that saw stop with an empty queue would
    /// exit before reading any of them. The handle is then awaited, because
    /// exiting the event loop drops the runtime and would abort a driver that
    /// still had the close queued.
    fn v4_shutdown(&mut self) {
        let commands = self.v4_release_before_close();
        let stop = self.stop_signal.clone();
        crate::multi::app::queue_shutdown(commands, |command| self.v4_send(command), &stop);
        if let Some(mut handle) = self.v4_handle.take() {
            handle.wait_finished();
        }
    }

    /// Give up the selected window's lease before the session stops.
    ///
    /// Held keys and buttons go first, then one `ControlReleased`, then
    /// `Finish`. `Finish` is part of this batch rather than left to
    /// [`v4::V4SessionHandle::stop`] so nothing can be queued after it. The
    /// returned commands are queued by [`Self::v4_shutdown`], before it sets
    /// stop.
    fn v4_release_before_close(&mut self) -> Vec<v4::SessionCommand> {
        let commands = match self.v4_control.take() {
            Some(mut control) => crate::multi::app::shutdown_commands(&mut control),
            None => vec![v4::SessionCommand::Finish],
        };
        self.v4_control_events = None;
        self.v4_presence = PresenceTracker::new();
        self.v4_cursors = RemoteCursors::new();
        commands
    }

    /// Ask the host for the selected window's input lease.
    fn v4_request_control(&mut self) -> Option<u64> {
        let (window, request_id, message) = {
            let control = self.v4_control.as_mut()?;
            let (request_id, message) = crate::multi::app::control_request_for(true, control)?;
            (control.window(), request_id, message)
        };
        self.v4_send(v4::SessionCommand::Control(message));
        tracing::info!(window, request_id, "requesting control");
        Some(request_id)
    }

    /// Give the selected window's lease up, releasing every held input first.
    fn v4_release_control(&mut self) -> bool {
        let (window, commands) = {
            let Some(control) = self.v4_control.as_mut() else {
                return false;
            };
            if control.state() == ControlState::Viewer {
                return false;
            }
            let window = control.window();
            let mut commands: Vec<v4::SessionCommand> = control
                .release_control()
                .into_iter()
                .map(v4::SessionCommand::Input)
                .collect();
            commands.push(v4::SessionCommand::Control(
                ControlMessage::ControlReleased {
                    window,
                    reason: nesprotocol::v4::input::CONTROL_RELEASE_RELEASED,
                },
            ));
            (window, commands)
        };
        self.v4_send_all(commands);
        tracing::info!(window, "released control");
        true
    }

    /// Answer a relayed request for the selected window.
    fn v4_decide_control(&mut self, accept: bool) -> bool {
        let (window, decision) = {
            let Some(control) = self.v4_control.as_mut() else {
                return false;
            };
            (control.window(), control.resolve_request(accept))
        };
        let Some(request_id) = decision.request_id else {
            return false;
        };
        let mut commands: Vec<v4::SessionCommand> = decision
            .releases
            .into_iter()
            .map(v4::SessionCommand::Input)
            .collect();
        commands.push(v4::SessionCommand::Control(
            ControlMessage::ControlDecision { request_id, accept },
        ));
        self.v4_send_all(commands);
        tracing::info!(window, request_id, accept, "answered a control request");
        true
    }

    /// Run one local control-menu command. It never sends game input: each
    /// action is the lease message (or local toggle) it names.
    fn v4_menu_action(&mut self, action: MenuAction) {
        match action {
            MenuAction::RequestOrRelease => {
                if self
                    .v4_control
                    .as_ref()
                    .is_some_and(|control| control.state() == ControlState::Viewer)
                {
                    self.v4_request_control();
                } else {
                    self.v4_release_control();
                }
            }
            MenuAction::Grant => {
                self.v4_decide_control(true);
            }
            MenuAction::Decline => {
                self.v4_decide_control(false);
            }
            MenuAction::ToggleCursors => {
                if let Some(control) = self.v4_control.as_mut() {
                    control.toggle_remote_cursors();
                }
            }
        }
    }

    /// Route one native event to the single v4 session's control state.
    ///
    /// The control menu is local UI drawn through `PaintOverlay` directly; the
    /// debug overlay's chord is not available in v4, so `DebugOverlay.control`
    /// is not published. The menu's state lives only in `ControlUi`.
    ///
    /// Returns `true` when the v4 path owns the event. Only then is the v2
    /// input path skipped, so a file/live/gamepad session keeps its existing
    /// behaviour untouched.
    fn route_v4_window_event(&mut self, event: &WindowEvent) -> bool {
        // A late or followed selection may have landed since the last turn.
        self.v4_sync_control_window();
        if self.v4_control.is_none() {
            return false;
        }
        let mut commands: Vec<v4::SessionCommand> = Vec::new();
        let mut menu_action = None;
        let mut presence_flush = None;
        let picture = self.v4_picture();
        {
            let Some(control) = self.v4_control.as_mut() else {
                return false;
            };
            match event {
                WindowEvent::ModifiersChanged(modifiers) => {
                    control.set_modifiers(modifiers.state())
                }
                WindowEvent::KeyboardInput { event, .. } => {
                    let key = UiKeyEvent::from_winit(event);
                    match control.key(&key) {
                        InputRoute::Send(input) => {
                            commands.push(v4::SessionCommand::Input(input));
                        }
                        InputRoute::Menu(action) => menu_action = Some(action),
                        // The chord is local UI; the next redraw reads the
                        // open state from the control UI.
                        InputRoute::Toggled => {
                            tracing::debug!(
                                window = control.window(),
                                open = control.overlay_open(),
                                "control menu toggled"
                            );
                        }
                        InputRoute::Dropped => {}
                    }
                }
                WindowEvent::Ime(ime) => {
                    // Only a commit is text. A preedit is the composition still
                    // being edited and would type characters not yet accepted.
                    if let Some(text) = crate::input::map_ime(ime)
                        && let InputRoute::Send(input) = control.ime_text(&text)
                    {
                        commands.push(v4::SessionCommand::Input(input));
                    }
                }
                WindowEvent::CursorMoved { position, .. } => {
                    let surface = self
                        .window
                        .as_ref()
                        .map(|window| {
                            let size = window.inner_size();
                            (size.width, size.height)
                        })
                        .unwrap_or((0, 0));
                    let Some((x, y)) = v4_pointer_position(picture, surface, *position) else {
                        // The committed picture is not known yet. Mapping
                        // against the surface would place the pointer in a
                        // letterbox bar; drop the event until it is.
                        return true;
                    };
                    if let InputRoute::Send(input) = control.pointer_motion(x, y) {
                        commands.push(v4::SessionCommand::Input(input));
                    }
                    let pointer = control.pointer();
                    self.v4_presence.queue(control.window(), pointer, false);
                    presence_flush = Some(false);
                }
                WindowEvent::MouseInput { state, button, .. } => {
                    if picture.is_none() {
                        return true;
                    }
                    if let Some(button) = crate::multi::app::pointer_button(*button) {
                        let pressed = *state == ElementState::Pressed;
                        if let InputRoute::Send(input) = control.pointer_button(button, pressed) {
                            commands.push(v4::SessionCommand::Input(input));
                        }
                        // Presence is not gated by the lease: a viewer's click
                        // still shows held to the other viewers.
                        self.v4_presence.set_button(button, pressed);
                        let pointer = control.pointer();
                        self.v4_presence.queue(control.window(), pointer, false);
                        presence_flush = Some(true);
                    }
                }
                WindowEvent::MouseWheel { delta, .. } => {
                    if picture.is_none() {
                        return true;
                    }
                    let (horizontal, amount) = crate::multi::app::wheel_delta(delta);
                    if let InputRoute::Send(input) = control.scroll(horizontal, amount) {
                        commands.push(v4::SessionCommand::Input(input));
                    }
                }
                WindowEvent::CursorLeft { .. } => {
                    // The pointer left this window: its cursor must go from the
                    // other viewers, not freeze where it last was.
                    let pointer = control.pointer();
                    self.v4_presence.queue(control.window(), pointer, true);
                    presence_flush = Some(true);
                }
                WindowEvent::Focused(focus) => {
                    self.window_focused = *focus;
                    if !*focus {
                        let was_controller = control.is_controller();
                        for release in control.focus_lost() {
                            commands.push(v4::SessionCommand::Input(release));
                        }
                        if was_controller {
                            let window = control.window();
                            commands.push(v4::SessionCommand::Control(
                                ControlMessage::ControlReleased {
                                    window,
                                    reason: nesprotocol::v4::input::CONTROL_RELEASE_RELEASED,
                                },
                            ));
                            tracing::info!(
                                window,
                                "window lost focus; released held input and the lease"
                            );
                        }
                    }
                }
                _ => return false,
            }
        }
        self.v4_send_all(commands);
        if let Some(force) = presence_flush {
            self.flush_v4_presence(force);
        }
        if let Some(action) = menu_action {
            self.v4_menu_action(action);
        }
        true
    }

    /// Deliver every host control frame the single v4 session has received.
    ///
    /// Grants are applied only when they answer a request this `ControlUi`
    /// made, through the same `grant_intent` the multi-window app uses. A
    /// grant delivered with no request in flight is acknowledged and handed
    /// straight back. The receiver is drained even when no window was selected,
    /// so a queue that fills cannot stall the session driver.
    fn drain_v4_control_events(&mut self) {
        let Some(events) = self.v4_control_events.as_mut() else {
            return;
        };
        let mut messages = Vec::new();
        while let Ok(message) = events.try_recv() {
            messages.push(message);
        }
        if messages.is_empty() {
            return;
        }
        let mut commands = Vec::new();
        if let Some(control) = self.v4_control.as_mut() {
            let remote = control.window();
            for message in messages {
                match message {
                    ControlMessage::ControlGranted { window, lease, .. } if window == remote => {
                        let (accepted, grant_commands) =
                            crate::multi::app::grant_intent(control, lease);
                        commands.extend(grant_commands);
                        if accepted {
                            tracing::info!(window = remote, lease, "control granted");
                        } else {
                            tracing::info!(
                                window = remote,
                                lease,
                                "a grant that did not answer this window's request was released"
                            );
                        }
                    }
                    // Presence is one map keyed by connection and window, not
                    // presenter state. Apply it before the control event can
                    // end the lease; a viewer's pointer is still shown.
                    ControlMessage::CursorPresence(presence)
                        if u64::from(presence.window) == remote =>
                    {
                        tracing::debug!(
                            connection = presence.connection,
                            x = presence.x,
                            y = presence.y,
                            removed = presence.removed,
                            "remote cursor presence"
                        );
                        self.v4_cursors.update(presence);
                    }
                    other => commands.extend(v4::apply_control_event(control, other)),
                }
            }
        } else {
            // No selected window: the frames name windows this client does not
            // present, and leaving them unread would eventually block the
            // driver's forwarding send.
            tracing::debug!(
                count = messages.len(),
                "discarding v4 control frames: no window is selected"
            );
        }
        self.v4_send_all(commands);
    }

    /// Follow the driver's current selection into the app's control state.
    ///
    /// `config.window` is only the launch-time choice. A late primary (an empty
    /// catalog at dial time) or a followed replacement is published by the
    /// driver; the `ControlUi` and presence must address that window, or every
    /// key would be dropped as a viewer and every presence update named the
    /// window that is gone.
    fn v4_sync_control_window(&mut self) {
        let Some(selected) = self
            .v4_handle
            .as_ref()
            .map(v4::V4SessionHandle::selected_window)
        else {
            return;
        };
        let (commands, changed) =
            v4::sync_control_window(&mut self.v4_control, selected, self.input_mode);
        if !changed {
            return;
        }
        self.v4_send_all(commands);
        self.v4_presence = PresenceTracker::new();
        self.v4_cursors = RemoteCursors::new();
        tracing::info!(
            window = ?selected,
            "the session's selected window changed; control follows it"
        );
    }

    fn window(&self) -> Option<Arc<Window>> {
        self.window.clone()
    }
}
impl ApplicationHandler for NestriApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.renderer.is_some() {
            return;
        }
        self.open_window(event_loop);
        match self.source.take() {
            Some(Source::Lobby) => {
                self.lobby = Some(lobby::Lobby::new(self._runtime.clone()));
                if let Some(window) = self.window.clone() {
                    window.set_cursor_visible(true);
                }
            }
            Some(source) => self.start_session(source),
            None => {}
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let window = match self.window() {
            Some(w) => w,
            None => return,
        };

        // The v4 path owns input as one presenter: its `ControlUi` decides
        // whether a viewer's key is dropped, a controller's key is sent, or
        // the chord/menu is local. Returns false for lifecycle events, which
        // fall through to the shell below.
        if self.route_v4_window_event(&event) {
            return;
        }

        // The overlay's pointer, under the gate egui had: Alt held or the full
        // overlay up. What reaches the game is decided elsewhere.
        if self.alt_held || self.overlay_takes_input() {
            self.ui_input
                .on_window_event(&event, window.scale_factor() * self.overlay_scale);
        }

        match event {
            WindowEvent::CloseRequested => {
                self.v4_shutdown();
                if let Some(ref h) = self.iroh_handle {
                    h.stop();
                }
                if let Some(d) = self.audio_decode_handle.take() {
                    d.stop();
                }
                if let Some(d) = self.video_decode_handle.take() {
                    d.stop();
                }
                event_loop.exit();
            }
            WindowEvent::Resized(_size) => {
                if let Some(ref mut r) = self.renderer {
                    r.resize();
                }
            }
            WindowEvent::ScaleFactorChanged {
                scale_factor: _scale_factor,
                ..
            } => {}
            WindowEvent::Focused(focus) => {
                self.window_focused = focus;
                if !focus {
                    self.alt_held = false;
                    self.shift_held = false;
                    self.ctrl_held = false;
                    if self.pointer_locked {
                        let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
                        window.set_cursor_visible(true);
                        self.pointer_locked = false;
                    }
                    // Released here and now, rather than left to the once-a-
                    // frame check: a window that has just lost focus may be
                    // occluded, and an occluded window can stop being asked to
                    // redraw entirely. The one case that most needs the
                    // release is the one least likely to get another frame.
                    self.update_key_gate();
                } else {
                    if !self.pointer_locked && !self.overlay_takes_input() {
                        self.pointer_locked = true;
                        let _ = window.set_cursor_grab(winit::window::CursorGrabMode::Confined);
                        window.set_cursor_visible(false);
                    }
                }
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        physical_key: PhysicalKey::Code(keycode),
                        state,
                        repeat,
                        ..
                    },
                ..
            } => {
                if repeat {
                    return;
                }
                let down = state == ElementState::Pressed;

                match keycode {
                    KeyCode::ControlLeft | KeyCode::ControlRight => self.ctrl_held = down,
                    KeyCode::ShiftLeft | KeyCode::ShiftRight => self.shift_held = down,
                    KeyCode::AltLeft | KeyCode::AltRight => {
                        self.alt_held = down;
                        if down {
                            if self.pointer_locked {
                                self.was_locked_before_alt = true;
                                let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
                                window.set_cursor_visible(true);
                            } else {
                                self.was_locked_before_alt = false;
                            }
                        } else {
                            if self.was_locked_before_alt {
                                let _ =
                                    window.set_cursor_grab(winit::window::CursorGrabMode::Confined);
                                window.set_cursor_visible(false);
                            }
                            self.was_locked_before_alt = false;
                        }
                    }
                    _ => {}
                }

                // Ctrl+Shift+L leaves a session started from the host list.
                if down && self.ctrl_held && self.shift_held && keycode == KeyCode::KeyL {
                    self.leave_session();
                    return;
                }

                // The host list takes the keyboard while it is up: there is
                // no game to send keys to.
                if self.lobby_showing() {
                    if down && let Some(lobby) = self.lobby.as_mut() {
                        lobby.key(keycode);
                    }
                    return;
                }

                // Ctrl+Shift+Q unlocks pointer
                if down && self.ctrl_held && self.shift_held && keycode == KeyCode::KeyQ {
                    if self.pointer_locked {
                        let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
                        window.set_cursor_visible(true);
                        self.pointer_locked = false;
                    }
                    return;
                }

                // Ctrl+Shift+D cycles the overlay: off, the stats bar, all
                // of it, off.
                if down && self.ctrl_held && self.shift_held && keycode == KeyCode::KeyD {
                    if let Some(ref mut o) = self.overlay {
                        o.mode = o.mode.next();
                    }
                    // Entering the full overlay releases the pointer, because
                    // it is about to be needed for the panels. Leaving it does
                    // not grab the pointer back: the person clicks when they
                    // are ready to play again, which is the same way a session
                    // starts.
                    if self.overlay_takes_input() && self.pointer_locked {
                        let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
                        window.set_cursor_visible(true);
                        self.pointer_locked = false;
                    }
                    // If moving changing move away, take back pointer
                    if !self.pointer_locked && !self.overlay_takes_input() {
                        self.pointer_locked = true;
                        let _ = window.set_cursor_grab(winit::window::CursorGrabMode::Confined);
                        window.set_cursor_visible(false);
                    }
                    self.update_key_gate();
                    return;
                }

                // Ctrl+Shift+P toggles post-processing stack
                if down && self.ctrl_held && self.shift_held && keycode == KeyCode::KeyP {
                    if let Some(ref mut r) = self.renderer {
                        r.postprocess.stack_enabled = !r.postprocess.stack_enabled;
                    }
                    return;
                }

                // A key pressed while the gate is shut never reaches the
                // game, so its release must not either: sending one for a key
                // the game never saw pressed is its own bug on repeat-heavy
                // input.
                let linux_code = keycode_to_linux(keycode);
                let forward = should_forward_key(
                    down,
                    self.keys_reach_game(),
                    self.keys_down.contains(&linux_code),
                );
                if !forward {
                    return;
                }
                if down {
                    self.keys_down.insert(linux_code);
                } else {
                    self.keys_down.remove(&linux_code);
                }
                if let Some(ref tx) = self.input_tx {
                    let mut buf = Vec::with_capacity(4);
                    nesprotocol::input::encode_key_event(&mut buf, down, linux_code);
                    send_input(tx, buf);
                }
            }
            WindowEvent::CursorMoved { .. } => {}
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = state == ElementState::Pressed;
                // Not while the full overlay is up: a click meant for a
                // panel would otherwise hand the pointer to the game behind
                // it, and the next thing the person did would go somewhere
                // they were not looking.
                if !self.pointer_locked && pressed && !self.alt_held && !self.overlay_takes_input()
                {
                    self.pointer_locked = true;
                    let _ = window.set_cursor_grab(winit::window::CursorGrabMode::Confined);
                    window.set_cursor_visible(false);
                }
                if let Some(ref tx) = self.input_tx {
                    let btn = match button {
                        winit::event::MouseButton::Left => 0,
                        winit::event::MouseButton::Middle => 1,
                        winit::event::MouseButton::Right => 2,
                        _ => return,
                    };
                    // The rule keys follow: a press only while the game has
                    // the pointer, a release only for a press it saw.
                    if !should_forward_key(
                        pressed,
                        self.pointer_reaches_game(),
                        self.buttons_down.contains(&btn),
                    ) {
                        return;
                    }
                    if pressed {
                        self.buttons_down.insert(btn);
                    } else {
                        self.buttons_down.remove(&btn);
                    }
                    let mut buf = Vec::with_capacity(3);
                    nesprotocol::input::encode_mouse_button(&mut buf, btn, pressed);
                    send_input(tx, buf);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if !self.pointer_reaches_game() {
                    // Scrolling a panel, not the game.
                    return;
                }
                if let Some(ref tx) = self.input_tx {
                    // Scale before truncating, not after. `x as i16 * 12`
                    // rounded the delta to a whole line first and multiplied
                    // the zero it produced, which is why a wheel scrolled and
                    // a touchpad did nothing.
                    let (fx, fy) = match delta {
                        winit::event::MouseScrollDelta::LineDelta(x, y) => {
                            (x * LINES_TO_WHEEL_UNITS, y * LINES_TO_WHEEL_UNITS)
                        }
                        winit::event::MouseScrollDelta::PixelDelta(pos) => {
                            (pos.x as f32, pos.y as f32)
                        }
                    };
                    self.scroll_remainder.0 += fx;
                    self.scroll_remainder.1 += fy;
                    let (dx, dy) = (
                        self.scroll_remainder.0.trunc(),
                        self.scroll_remainder.1.trunc(),
                    );
                    self.scroll_remainder.0 -= dx;
                    self.scroll_remainder.1 -= dy;
                    let (dx, dy) = (
                        dx.clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                        dy.clamp(i16::MIN as f32, i16::MAX as f32) as i16,
                    );
                    if dx != 0 || dy != 0 {
                        let mut buf = Vec::new();
                        nesprotocol::input::encode_mouse_wheel(&mut buf, dx, dy);
                        send_input(tx, buf);
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                // Frames are drawn when they arrive. Holding them back to
                // land on a refresh boundary is built, measured, and not used:
                // `Reconstructor::release_for` carries the numbers and what
                // would have to change before it earns its place.
                let render_started = Instant::now();

                // The deblock grid depends on which codec is being decoded, and
                // a live sender can switch mid-session, so this is checked every
                // frame rather than once at startup. It only reaches the pass
                // when it actually changes.
                if let (Some(vh), Some(r)) =
                    (self.video_decode_handle.as_ref(), self.renderer.as_mut())
                {
                    let active = nesrecon::codec_from_u8(vh.active_codec.load(Ordering::Relaxed));
                    if active.is_some() && active != self.applied_codec {
                        let c = active.expect("checked just above");
                        tracing::info!("deblock grid following codec {c:?}");
                        r.set_codec(c);
                        self.applied_codec = active;
                    }
                }

                if self.stop_signal.load(Ordering::Relaxed) {
                    self.v4_shutdown();
                    if let Some(ref h) = self.iroh_handle {
                        h.stop();
                    }
                    if let Some(d) = self.audio_decode_handle.take() {
                        d.stop();
                    }
                    if let Some(d) = self.video_decode_handle.take() {
                        d.stop();
                    }
                    event_loop.exit();
                    return;
                }

                // Leaving, from the overlay's button or a long Home hold.
                let home_held = if self.can_leave() {
                    self.gamepads.as_ref().and_then(|g| g.home_held())
                } else {
                    None
                };
                let leave_clicked = self
                    .overlay
                    .as_mut()
                    .is_some_and(|o| std::mem::take(&mut o.leave_requested));
                if leave_clicked || home_held.is_some_and(|h| h >= HOME_HOLD_LEAVES) {
                    self.leave_session();
                }
                // The session ending on the host's side -- the game quit, or
                // was stopped -- rather than leaving a frozen picture up.
                let host_ended = self.iroh_handle.as_ref().is_some_and(|h| h.ended());
                if self.can_leave()
                    && (host_ended || self.lobby.as_ref().is_some_and(|l| l.stream_ended()))
                {
                    tracing::info!("the session ended on the host; back to the host list");
                    self.leave_session_saying(Some("The game has ended.".into()));
                } else if host_ended && self.lobby.is_none() {
                    tracing::info!("the session ended on the host; nothing left to show");
                    self.stop_signal.store(true, Ordering::SeqCst);
                }
                let home_held = home_held.filter(|h| *h >= HOME_HOLD_SHOWN && self.can_leave());
                let can_leave = self.can_leave();
                if let Some(o) = self.overlay.as_mut() {
                    o.can_leave = can_leave;
                }

                self.update_key_gate();

                // Read before the overlay is borrowed mutably.
                let present_mode = self.renderer.as_ref().map(|r| r.pacing().1).unwrap_or("?");

                // Update overlay stats before building the overlay
                if let Some(ref mut o) = self.overlay {
                    o.set_pipeline_stats(&self.pipeline_stats.blocking_lock());
                    if let Some(ref vh) = self.video_decode_handle {
                        // Units taken minus frames produced: what the decoder is
                        // sitting on. Measured rather than assumed, because it
                        // is the largest single latency term found so far and
                        // nothing else in this client could see it.
                        let consumed = vh.units_consumed.load(Ordering::Relaxed);
                        let decoded = vh.frame_counts.decoded();
                        // Discards have to come out. Units in minus frames out
                        // is the hold *plus* everything thrown away, and
                        // discards never come back — a client that joined
                        // before a keyframe read as holding a hundred frames
                        // for the rest of the session while really holding
                        // five.
                        let discarded = vh.frame_counts.discarded();
                        o.decoder_held = consumed.saturating_sub(decoded).saturating_sub(discarded);
                        o.frames_dropped = vh.frame_counts.dropped();
                    }
                    if let Some(ref r) = self.renderer {
                        let (interval, since) = r.present_timing();
                        o.refresh_ms = interval.map(|d| d.as_secs_f64() * 1000.0);
                        o.since_scanout_ms = since;
                    }
                    if let Some(ref codec) = *self.stream_codec.blocking_lock() {
                        o.stream_codec = Some(codec.clone());
                    }
                    o.decode_support = self.decode_support.clone();
                    if let Some(ref r) = self.renderer {
                        o.phases = r.render_phases();
                    }
                    o.present_mode = present_mode;
                    // Read from the converter rather than tracked alongside it,
                    // so what is shown is what was applied to the picture on
                    // screen and cannot drift from it.
                    if let Some(ref r) = self.renderer {
                        let (space, range, range_known, layout) = r.colour_applied();
                        o.stream_colour = Some(debug_overlay::StreamColour {
                            bit_depth: layout.bit_depth,
                            full_range: range == nesrecon::ColourRange::Full,
                            range_known,
                            hdr: space == nesrecon::ColourSpace::Hdr2100Pq,
                        });
                    }
                    let sd = *self.stream_dims.blocking_lock();
                    o.stream_width = sd.0;
                    o.stream_height = sd.1;
                    if let Some(ref rx) = self.video_rx_stats {
                        let rx = *rx.blocking_lock();
                        o.set_reassembly_stats(&rx.reassembly);
                        o.set_arrival_jitter(&rx.arrival);
                        o.link = rx.link;
                        o.pyrowave = rx.pyrowave;
                    }
                    // Cursor stats from renderer
                    if let Some(ref r) = self.renderer {
                        let cs = r.cursor_state.blocking_lock().clone();
                        o.cursor_x = cs.x;
                        o.cursor_y = cs.y;
                        o.cursor_visible = cs.visible;
                    }
                    // Post-process latencies
                    if let Some(ref r) = self.renderer {
                        let pp = &r.postprocess;
                        for (i, cfg) in pp.configs().iter().enumerate() {
                            let lat =
                                pp.pass_latency_for_config(i).unwrap_or(0) as f64 / 1_000_000.0;
                            match cfg.pass_type {
                                nesrecon::PassType::Deblock => {
                                    o.deblock_on = cfg.enabled;
                                    o.deblock_ms = lat;
                                }
                                nesrecon::PassType::Deband => {
                                    o.deband_on = cfg.enabled;
                                    o.deband_ms = lat;
                                }
                                nesrecon::PassType::EASU => {
                                    o.easu_on = cfg.enabled;
                                    o.easu_ms = lat;
                                }
                                nesrecon::PassType::CAS => {
                                    o.cas_on = cfg.enabled;
                                    o.cas_ms = lat;
                                }
                            }
                        }
                    }
                    // Decode latency from decode thread
                    if let Some(ref vh) = self.video_decode_handle {
                        o.decode_ms = vh.decode_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0;
                    }
                }

                // Build the scene drawn over the picture: the host list while
                // there is no session, otherwise the debug overlay, and the
                // hold-to-leave banner over either.
                let lobby_showing = self.lobby_showing();
                let mut lobby_outcome = lobby::Outcome::Stay;
                let overlay_draws = self.overlay.as_ref().is_some_and(|o| o.mode.draws());
                // The control menu is local UI: text from the selected
                // window's `ControlUi`, drawn through `PaintOverlay` only.
                let control_menu = self
                    .v4_control
                    .as_ref()
                    .filter(|control| control.overlay_open())
                    .map(|control| control.control_menu_text());
                let v4_picture = self.v4_picture();
                let v4_remote = self
                    .v4_control
                    .as_ref()
                    .and_then(|control| u32::try_from(control.window()).ok());
                let v4_has_cursors = v4_picture.is_some()
                    && v4_remote.is_some_and(|window| self.v4_cursors.has_window(window));
                let mut overlay_frame: Option<(nespaint::Scene, f32)> = match self
                    .paint_overlay
                    .as_mut()
                {
                    Some(p)
                        if lobby_showing
                            || overlay_draws
                            || home_held.is_some()
                            || control_menu.is_some()
                            || v4_has_cursors =>
                    {
                        // Input above is converted at this same scale, so
                        // the pointer and what it points at agree.
                        let sf = window.scale_factor() * self.overlay_scale;
                        let size = window.inner_size().to_logical::<f32>(sf);
                        let mut ctx = ui::Ctx::new(
                            &mut p.text,
                            &mut self.ui_memory,
                            &self.ui_input,
                            [size.width, size.height],
                            sf as f32,
                        );
                        if lobby_showing {
                            if let Some(lobby) = self.lobby.as_mut() {
                                lobby_outcome = lobby.show(&mut ctx);
                            }
                        } else if let Some(o) = self.overlay.as_mut().filter(|_| overlay_draws) {
                            o.run(
                                &mut ctx,
                                self.renderer.as_mut().map(|r| &mut r.postprocess),
                                self.hub_msg_tx.as_ref(),
                                self.control_mode_tx.as_ref(),
                            );
                        }
                        // The control menu is PaintOverlay-only in v4; no debug
                        // overlay mode publishes it, so it is drawn whenever
                        // the menu is open.
                        if let Some(menu) = control_menu.as_deref() {
                            ctx.window("Control")
                                .default_pos([16.0, 16.0])
                                .resizable(false)
                                .show(&mut ctx, |ui| {
                                    ui.label(
                                        ui::RichText::new("[Control]")
                                            .color(nespaint::Rgba::rgb8(255, 220, 140)),
                                    );
                                    for line in menu.lines() {
                                        ui.label(line);
                                    }
                                });
                        }
                        if let Some(held) = home_held {
                            ctx.top_banner(220.0, |ui| {
                                ui.label("Hold to leave the session");
                                ui.progress(held.as_secs_f32() / HOME_HOLD_LEAVES.as_secs_f32());
                            });
                        }
                        Some((ctx.finish(), sf as f32))
                    }
                    _ => None,
                };
                // Remote cursors live in the picture rect, not the window:
                // the same clip the renderer letterboxes to. Drawing is
                // suppressed by H but the map keeps every entry.
                if let Some((scene, sf)) = overlay_frame.as_mut()
                    && let (Some(remote), Some(picture), Some(paint)) =
                        (v4_remote, v4_picture, self.paint_overlay.as_mut())
                {
                    let extent = window.inner_size();
                    let (x, y, width, height) =
                        multi::cursors::picture_rect(picture, (extent.width, extent.height));
                    let scale = f64::from(*sf);
                    let area = nespaint::Bounds::new(
                        (x / scale) as f32,
                        (y / scale) as f32,
                        (width / scale) as f32,
                        (height / scale) as f32,
                    );
                    let hidden = self
                        .v4_control
                        .as_ref()
                        .is_some_and(|control| control.cursors_hidden());
                    self.v4_cursors
                        .draw(remote, area, hidden, &mut paint.text, *sf, scene);
                }
                self.ui_input.end_frame();

                // With no session there is no decoder to draw from: present the
                // placeholder with the host list over it.
                if self.video_decode_handle.is_none()
                    && let Some(renderer) = self.renderer.as_mut()
                {
                    if let Some(o) = self.paint_overlay.as_mut() {
                        o.set_frame(overlay_frame.take());
                    }
                    let overlay_ref = self
                        .paint_overlay
                        .as_mut()
                        .map(|o| o as &mut dyn nesrecon::Overlay);
                    if let Err(e) = renderer.render_idle(overlay_ref) {
                        tracing::error!("vulkan render: {e:#}");
                    }
                }
                if let lobby::Outcome::Stream(ticket) = lobby_outcome {
                    tracing::info!(
                        stream = ticket.stream_name,
                        "starting the stream picked from the host list"
                    );
                    self.start_session(Source::Live { ticket });
                    if let Some(o) = self.overlay.as_mut() {
                        o.can_leave = true;
                    }
                }

                // A decoder failed to build, so this client decodes less than
                // the host was told. Saying so is what moves the host off the
                // codec it failed on.
                if self
                    .video_decode_handle
                    .as_ref()
                    .is_some_and(|h| h.capabilities_changed.swap(false, Ordering::Relaxed))
                {
                    self.restate_capabilities();
                }

                // Vulkan render
                if let (Some(renderer), Some(video_decode)) =
                    (&mut self.renderer, &mut self.video_decode_handle)
                {
                    if let Some(o) = self.paint_overlay.as_mut() {
                        o.set_frame(overlay_frame);
                    }
                    let overlay_ref = self
                        .paint_overlay
                        .as_mut()
                        .map(|o| o as &mut dyn nesrecon::Overlay);
                    if let Err(e) = renderer.render(video_decode, overlay_ref) {
                        // `{e:#}`, not `{e}`: this is an `anyhow::Error`, and the
                        // plain form prints only the outermost context — every
                        // Vulkan error arrived here as the bare word
                        // "queue_present" with the `VkResult` underneath it
                        // thrown away, which is the one thing needed to act on it.
                        tracing::error!("vulkan render: {e:#}");
                    }
                    // Lockstep pacing waits on this, so it must advance exactly
                    // once per decoded frame that reached the screen — not once
                    // per redraw, of which there are many with no new frame.
                    if renderer.frames_drained > 0 {
                        let first_index = self
                            .rendered_count
                            .fetch_add(renderer.frames_drained as u64, Ordering::SeqCst);

                        // Dump before the count is observed by anything else, so
                        // under lockstep the source is still blocked and no
                        // later frame can overwrite the chain's output image
                        // while we are reading it.
                        if let Some(dumper) = self.dumper.as_mut() {
                            match renderer.readback_output() {
                                Ok(Some(frame)) => {
                                    if dumper.written() == 0 {
                                        dumper.set_passes(renderer.postprocess.configs());
                                        dumper.set_dims(
                                            renderer.decoded_dims(),
                                            (frame.width, frame.height),
                                        );
                                        dumper.set_provenance(
                                            renderer.gpu_name(),
                                            renderer.driver_name(),
                                        );
                                    }
                                    if let Err(e) = dumper.write(
                                        first_index,
                                        &frame,
                                        renderer.pass_latencies_ns(),
                                    ) {
                                        tracing::error!("frame dump: {e}");
                                    }
                                }
                                Ok(None) => tracing::warn!(
                                    "post-process chain produced no output; nothing to dump"
                                ),
                                Err(e) => tracing::error!("readback: {e}"),
                            }
                        }
                    }
                    // What the host says this stream is, applied before the
                    // probe reads it so the two never disagree about which
                    // space the numbers are in.
                    if let Some(handle) = self.iroh_handle.as_ref()
                        && let Ok(declared) = handle.stream_colour.try_lock()
                        && let Some(colour) = *declared
                    {
                        drop(declared);
                        self.stream_colour.apply(colour, renderer);
                    }
                    // The stream's own word, which outranks the host's: it
                    // arrives as the frames rather than beside them.
                    if let Some(handle) = self.iroh_handle.as_ref()
                        && let Ok(described) = handle.bitstream_colour.try_lock()
                        && let Some(colour) = *described
                    {
                        drop(described);
                        self.stream_colour.apply_bitstream(colour, renderer);
                    }
                    // Independent of a declaration arriving: the peak is
                    // measured from the frames themselves and only settles
                    // once some of them have been bright.
                    self.stream_colour.refresh_peak(renderer);
                    if renderer.frames_drained > 0 {
                        self.signal_probe.maybe_sample(&renderer);
                    }
                    // Not hung off the overlay, which is optional: a client
                    // running without it still has to stop asking for
                    // keyframes once it no longer needs them, and a flag only
                    // set when a debug window happens to be open is a
                    // behaviour difference nobody would look for.
                    if renderer.frames_drained > 0
                        && let Some(handle) = self.iroh_handle.as_ref()
                    {
                        handle
                            .decoding_started
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    if let Some(ref mut o) = self.overlay {
                        // Track decode frames
                        for _ in 0..renderer.frames_drained {
                            o.on_decode_frame();
                        }
                        o.on_render_frame();
                    }
                    // Unconditional, and not hung off the overlay: the overlay
                    // is optional and this is the measurement that says whether
                    // the display cadence is the fault. Reading the hand-off's
                    // drop total here puts it on the same line as the gap it
                    // causes.
                    self.cadence.redraw(renderer.frames_drained);
                    self.cadence
                        .maybe_report(video_decode.frame_counts.dropped());
                }

                // A file source that has run out is the end of the run. Without
                // this a dumping run would sit on the last frame forever and a
                // sweep could never be scripted.
                if let Some(ref fs) = self.file_source {
                    let total = fs.total;
                    let sent = fs.sent.load(Ordering::Relaxed);
                    let rendered = self.rendered_count.load(Ordering::Relaxed);
                    if total > 0 && sent >= total {
                        // Drained means the pipeline is quiet: every unit
                        // decoded, and every frame it published either shown or
                        // counted as dropped.
                        //
                        // This used to be `rendered >= total`, on the same false
                        // premise the lockstep wait had — "under lockstep every
                        // unit sent is a frame rendered". A decoder holds
                        // frames, so `rendered` never reaches `total`, the test
                        // never passed, and every run fell through to the 500 ms
                        // deadline and stopped with whatever had drained by
                        // then. On the 600-unit corpus that lost the last 31
                        // frames, and `nescompare` rightly refused the dump.
                        let (consumed, decoded, dropped, tail_out) = self
                            .video_decode_handle
                            .as_ref()
                            .map(|h| {
                                (
                                    h.units_consumed.load(Ordering::Relaxed),
                                    h.frame_counts.decoded(),
                                    h.frame_counts.dropped(),
                                    h.drain_complete.load(Ordering::SeqCst),
                                )
                            })
                            .unwrap_or((total, rendered, 0, true));
                        // `tail_out` is the term that stops this being a race.
                        // The other two go true the instant the last unit is
                        // decoded — before the decode thread has even seen its
                        // input close, let alone let out the pictures it is
                        // still holding. Stopping there sends those pictures
                        // through the shutdown `flush` instead, all at once
                        // into a single-frame hand-off, and the dump comes out
                        // short by the decoder's reordering depth. Wait for the
                        // drain to say it is finished.
                        let drained =
                            consumed >= total && tail_out && rendered + dropped >= decoded;

                        let deadline = *self
                            .input_done_at
                            .get_or_insert_with(std::time::Instant::now);
                        // The deadline is the backstop for a pipeline that will
                        // not settle — a decoder still holding pictures it will
                        // only release on flush, most of all. It is not the
                        // normal path, and a run that hits it says so.
                        let timed_out = deadline.elapsed() > std::time::Duration::from_millis(2000);
                        if drained || timed_out {
                            if timed_out && !drained {
                                tracing::warn!(
                                    "end of input did not drain: {sent} units sent, \
                                     {consumed} decoded, {decoded} frames published, \
                                     {rendered} shown, {dropped} dropped, \
                                     tail released: {tail_out} — a dump from \
                                     this run is short and cannot be compared"
                                );
                            }
                            // Every term, always: a run that lost frames and
                            // one that never produced them look identical from
                            // "600 sent, 573 rendered" alone, and they need
                            // opposite fixes.
                            tracing::info!(
                                "end of input: {sent} units sent, {consumed} decoded, \
                                 {decoded} frames published, {rendered} shown, \
                                 {dropped} dropped"
                            );
                            self.stop_signal.store(true, Ordering::SeqCst);
                        }
                    }
                }

                // Deliberately not `request_redraw` -- that is what made
                // this loop redraw as fast as the GPU allowed, measured on one
                // machine at over 400 frames a second against a sixty frame
                // stream. Five sixths of that work never reached a display,
                // and it was competing with the decoder for the same GPU.
                //
                // A decoded frame landing wakes the loop instead (see the
                // waker registered with the frame source), so this only sets
                // how long to wait when none does.
                let phases = self
                    .renderer
                    .as_ref()
                    .map(|r| r.render_phases())
                    .unwrap_or_default();
                let _ = render_started;

                // One line per frame into the record's accumulator. The
                // interval is the one that answers whether pacing helps: a
                // mean near the stream period says nothing, and the spread is
                // the stutter.
                if let Some(ref h) = self.iroh_handle {
                    let interval = self
                        .last_redraw
                        .map(|last| Instant::now().duration_since(last).as_secs_f64() * 1e3);
                    if let Ok(mut t) = h.render_timing.try_lock() {
                        t.set_refresh(
                            self.renderer
                                .as_ref()
                                .and_then(|r| r.present_timing().0)
                                .map(|d| d.as_secs_f64() * 1e3)
                                .unwrap_or(0.0),
                        );
                        // Zero hold: nothing is paced. The column stays so a
                        // record taken now and one taken if pacing ever returns
                        // can be compared without a schema change.
                        t.push(0.0, phases.work_ms(), interval);
                    }
                }
                self.last_redraw = Some(Instant::now());
                let floor = if self.overlay_takes_input() {
                    OVERLAY_REDRAW
                } else {
                    IDLE_REDRAW
                };
                event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + floor));
            }
            _ => {}
        }
    }

    /// Ask for the redraw the idle floor was waiting for.
    ///
    /// `ControlFlow::WaitUntil` wakes the loop and nothing more -- it does not
    /// produce a `RedrawRequested` by itself. Frames arriving drive the redraws
    /// that matter; this is what repaints a window whose stream has stopped,
    /// and without it a stall freezes the stats bar that would have explained
    /// the stall.
    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        // The driver may have selected a late primary since the last turn;
        // apply it before control frames are matched against a window.
        self.v4_sync_control_window();
        // Host control frames are delivered here, before the redraw decision,
        // so a grant or a release that arrived since the last wake changes the
        // menu and the next event's route. The v2 path has no receiver and
        // this is a no-op for it.
        self.drain_v4_control_events();
        let Some(window) = self.window() else {
            return;
        };
        // The same floor the redraw set its wake-up by. Waking on the
        // overlay's and then waiting out the idle one here held a panel being
        // dragged over a still picture to fifteen frames a second.
        let floor = if self.overlay_takes_input() {
            OVERLAY_REDRAW
        } else {
            IDLE_REDRAW
        };
        let now = Instant::now();
        let due = self
            .last_redraw
            .is_none_or(|last| now.duration_since(last) >= floor);
        if due {
            window.request_redraw();
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.v4_shutdown();
        if let Some(dumper) = self.dumper.take() {
            if let Err(e) = dumper.finish() {
                tracing::error!("run.json: {e}");
            }
        }

        // Teardown order, spelled out because the default is wrong. The overlay
        // painter frees its Vulkan objects on the device that `Reconstructor`
        // owns, so it goes first, explicitly — struct field order would drop the
        // reconstructor first and free them on a destroyed device. Also stop
        // the decoder before the device it shares goes away.
        //
        // The renderer gives its decoded pictures back before the decoder goes,
        // not after: a picture borrows a decoder-owned image, so the other order
        // leaves the renderer holding images that the decoder's drop has already
        // invalidated. pixelforge warns about it rather than crashing, which is
        // why it went unnoticed.
        if let Some(r) = self.renderer.as_mut() {
            r.release_decoded_pictures();
        }
        if let Some(d) = self.video_decode_handle.take() {
            d.stop();
        }
        if let (Some(o), Some(r)) = (self.paint_overlay.as_mut(), self.renderer.as_ref()) {
            // SAFETY: idle first, so nothing the overlay recorded is running.
            unsafe {
                let _ = r.ctx.wait_idle();
                o.destroy(&r.ctx.device);
            }
        }
        self.paint_overlay = None;
        self.renderer = None;
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if !self.pointer_locked || self.alt_held {
            return;
        }
        match event {
            DeviceEvent::MouseMotion { delta } => {
                if let Some(ref tx) = self.input_tx {
                    let dx = delta.0 as i16;
                    let dy = delta.1 as i16;
                    if dx == 0 && dy == 0 {
                        return;
                    }
                    let mut buf = Vec::with_capacity(5);
                    nesprotocol::input::encode_mouse_move(&mut buf, dx, dy);
                    send_input(tx, buf);
                }
            }
            _ => {}
        }
    }
}

fn keycode_to_linux(code: KeyCode) -> u16 {
    match code {
        KeyCode::KeyA => 30,
        KeyCode::KeyB => 48,
        KeyCode::KeyC => 46,
        KeyCode::KeyD => 32,
        KeyCode::KeyE => 18,
        KeyCode::KeyF => 33,
        KeyCode::KeyG => 34,
        KeyCode::KeyH => 35,
        KeyCode::KeyI => 23,
        KeyCode::KeyJ => 36,
        KeyCode::KeyK => 37,
        KeyCode::KeyL => 38,
        KeyCode::KeyM => 50,
        KeyCode::KeyN => 49,
        KeyCode::KeyO => 24,
        KeyCode::KeyP => 25,
        KeyCode::KeyQ => 16,
        KeyCode::KeyR => 19,
        KeyCode::KeyS => 31,
        KeyCode::KeyT => 20,
        KeyCode::KeyU => 22,
        KeyCode::KeyV => 47,
        KeyCode::KeyW => 17,
        KeyCode::KeyX => 45,
        KeyCode::KeyY => 21,
        KeyCode::KeyZ => 44,
        KeyCode::Digit0 => 11,
        KeyCode::Digit1 => 2,
        KeyCode::Digit2 => 3,
        KeyCode::Digit3 => 4,
        KeyCode::Digit4 => 5,
        KeyCode::Digit5 => 6,
        KeyCode::Digit6 => 7,
        KeyCode::Digit7 => 8,
        KeyCode::Digit8 => 9,
        KeyCode::Digit9 => 10,
        KeyCode::F1 => 59,
        KeyCode::F2 => 60,
        KeyCode::F3 => 61,
        KeyCode::F4 => 62,
        KeyCode::F5 => 63,
        KeyCode::F6 => 64,
        KeyCode::F7 => 65,
        KeyCode::F8 => 66,
        KeyCode::F9 => 67,
        KeyCode::F10 => 68,
        KeyCode::F11 => 87,
        KeyCode::F12 => 88,
        KeyCode::Escape => 1,
        KeyCode::Space => 57,
        KeyCode::Enter => 28,
        KeyCode::Tab => 15,
        KeyCode::Backspace => 14,
        KeyCode::CapsLock => 58,
        KeyCode::ShiftLeft => 42,
        KeyCode::ShiftRight => 54,
        KeyCode::ControlLeft => 29,
        KeyCode::ControlRight => 97,
        KeyCode::AltLeft => 56,
        KeyCode::AltRight => 100,
        KeyCode::SuperLeft => 125,
        KeyCode::SuperRight => 126,
        KeyCode::ArrowUp => 103,
        KeyCode::ArrowDown => 108,
        KeyCode::ArrowLeft => 105,
        KeyCode::ArrowRight => 106,
        KeyCode::Insert => 110,
        KeyCode::Delete => 111,
        KeyCode::Home => 102,
        KeyCode::End => 107,
        KeyCode::PageUp => 104,
        KeyCode::PageDown => 109,
        KeyCode::Numpad0 => 82,
        KeyCode::Numpad1 => 79,
        KeyCode::Numpad2 => 80,
        KeyCode::Numpad3 => 81,
        KeyCode::Numpad4 => 75,
        KeyCode::Numpad5 => 76,
        KeyCode::Numpad6 => 77,
        KeyCode::Numpad7 => 71,
        KeyCode::Numpad8 => 72,
        KeyCode::Numpad9 => 73,
        KeyCode::NumpadAdd => 78,
        KeyCode::NumpadSubtract => 74,
        KeyCode::NumpadMultiply => 55,
        KeyCode::NumpadDivide => 98,
        KeyCode::NumpadEnter => 96,
        KeyCode::NumpadDecimal => 83,
        KeyCode::Minus => 12,
        KeyCode::Equal => 13,
        KeyCode::BracketLeft => 26,
        KeyCode::BracketRight => 27,
        KeyCode::Semicolon => 39,
        KeyCode::Quote => 40,
        KeyCode::Comma => 51,
        KeyCode::Period => 52,
        KeyCode::Slash => 53,
        KeyCode::Backslash => 43,
        KeyCode::Backquote => 41,
        KeyCode::NumLock => 69,
        KeyCode::ScrollLock => 70,
        KeyCode::Pause => 119,
        KeyCode::PrintScreen => 99,
        _ => 0,
    }
}

/// What to ask the sender for when the session opens.
///
/// Every field is optional and an absent one is left as it is. That is the
/// whole point of the type: the settings message says four things at once, and
/// asking for one of them used to mean naming the rest. `--bitrate` sent
/// `CODEC_H264` and `DEPTH_8` beside the number, so asking an AV1 ten-bit
/// session for a different bitrate quietly took it down to eight-bit H.264.
#[derive(Debug, Clone, Copy, Default)]
pub struct EncodeRequest {
    pub bitrate_kbps: Option<u32>,
    pub codec: Option<u8>,
    pub depth: Option<u8>,
    /// PyroWave's chroma format, one of `nesprotocol::pyrowave::CHROMA_*`.
    /// Only said with a PyroWave request.
    pub chroma: Option<u8>,
}

impl EncodeRequest {
    /// The message to send, and what it says, or `None` when it asks nothing.
    pub fn payload(&self) -> Option<(Vec<u8>, String)> {
        if self.bitrate_kbps.is_none() && self.codec.is_none() && self.depth.is_none() {
            return None;
        }
        if self.codec == Some(nesprotocol::CODEC_PYROWAVE) {
            // Always a set rate; zero asks for the hub's default. The packet
            // size is the hub's to fill in, since only it sees the path.
            let mut payload = Vec::with_capacity(10);
            nesprotocol::encode_settings(
                &mut payload,
                &nesprotocol::EncodeSettings {
                    codec: nesprotocol::CODEC_PYROWAVE,
                    rate_control: nesprotocol::RC_CBR,
                    value: self.bitrate_kbps.unwrap_or(0),
                    bit_depth: Some(self.depth.unwrap_or(nesprotocol::DEPTH_8)),
                    chroma: Some(self.chroma.unwrap_or(nesprotocol::pyrowave::CHROMA_420)),
                    packet_size: None,
                },
            );
            return Some((payload, self.describe()));
        }
        let mut payload = Vec::with_capacity(7);
        nesprotocol::encode_encode_settings(
            &mut payload,
            self.codec.unwrap_or(nesprotocol::CODEC_KEEP),
            self.bitrate_kbps
                .map_or(nesprotocol::RC_KEEP, |_| nesprotocol::RC_CBR),
            self.bitrate_kbps.unwrap_or(0),
            self.depth.unwrap_or(nesprotocol::DEPTH_8),
        );
        // The depth byte is the last one and the sender reads it as optional,
        // so dropping it is how a message says nothing about the depth. There
        // is no sentinel for it the way there is for the codec and the rate
        // control.
        if self.depth.is_none() {
            payload.truncate(6);
        }
        Some((payload, self.describe()))
    }

    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(codec) = self.codec {
            parts.push(nesprotocol::codec_name(codec).to_string());
        }
        if let Some(depth) = self.depth {
            parts.push(format!(
                "{}-bit",
                if depth == nesprotocol::DEPTH_10 {
                    10
                } else {
                    8
                }
            ));
        }
        if let Some(chroma) = self.chroma {
            parts.push(
                if chroma == nesprotocol::pyrowave::CHROMA_444 {
                    "4:4:4"
                } else {
                    "4:2:0"
                }
                .to_string(),
            );
        }
        if let Some(kbps) = self.bitrate_kbps {
            parts.push(format!("{kbps} kbps CBR"));
        }
        parts.join(", ")
    }
}

/// The protocol's number for a codec named on the command line.
///
/// Panics on anything else, which clap has already refused.
pub fn codec_id(name: &str) -> u8 {
    match name {
        "av1" => nesprotocol::CODEC_AV1,
        "h265" => nesprotocol::CODEC_H265,
        "pyrowave" => nesprotocol::CODEC_PYROWAVE,
        _ => nesprotocol::CODEC_H264,
    }
}

/// The protocol's number for a bit depth named on the command line.
pub fn depth_id(name: &str) -> u8 {
    match name {
        "10" => nesprotocol::DEPTH_10,
        _ => nesprotocol::DEPTH_8,
    }
}

#[cfg(test)]
mod encode_request_tests {
    use super::EncodeRequest;

    /// A PyroWave request always names a rate and a chroma, and never a
    /// packet size: that one is the hub's, which can see the path.
    #[test]
    fn a_pyrowave_request_leaves_the_packet_size_to_the_hub() {
        let (payload, said) = EncodeRequest {
            bitrate_kbps: Some(400_000),
            codec: Some(nesprotocol::CODEC_PYROWAVE),
            depth: None,
            chroma: Some(nesprotocol::pyrowave::CHROMA_444),
        }
        .payload()
        .expect("something was asked");
        let s = nesprotocol::decode_encode_settings_ext(&payload).unwrap();
        assert_eq!(s.codec, nesprotocol::CODEC_PYROWAVE);
        assert_eq!((s.rate_control, s.value), (nesprotocol::RC_CBR, 400_000));
        assert_eq!(s.chroma, Some(nesprotocol::pyrowave::CHROMA_444));
        assert_eq!(s.packet_size, None);
        assert!(said.contains("4:4:4"), "{said}");
    }

    /// Without a rate the hub's default applies, which zero asks for.
    #[test]
    fn a_pyrowave_request_without_a_rate_asks_for_the_default() {
        let (payload, _) = EncodeRequest {
            codec: Some(nesprotocol::CODEC_PYROWAVE),
            ..Default::default()
        }
        .payload()
        .unwrap();
        let s = nesprotocol::decode_encode_settings_ext(&payload).unwrap();
        assert_eq!((s.rate_control, s.value), (nesprotocol::RC_CBR, 0));
        assert_eq!(s.chroma, Some(nesprotocol::pyrowave::CHROMA_420));
    }

    /// The regression: asking for a bitrate said three things, two of which
    /// nobody asked for.
    #[test]
    fn a_bitrate_alone_says_nothing_about_the_codec_or_the_depth() {
        let (payload, said) = EncodeRequest {
            bitrate_kbps: Some(9000),
            ..Default::default()
        }
        .payload()
        .unwrap();
        assert_eq!(payload[0], nesprotocol::CODEC_KEEP);
        assert_eq!(payload.len(), 6, "the depth byte should not be there");
        assert_eq!(said, "9000 kbps CBR");
    }

    /// And a codec alone must not take the bitrate away from whoever is
    /// managing it -- in Auto mode that is the controller.
    #[test]
    fn a_codec_alone_says_nothing_about_the_rate() {
        let (payload, _) = EncodeRequest {
            codec: Some(nesprotocol::CODEC_AV1),
            ..Default::default()
        }
        .payload()
        .unwrap();
        assert_eq!(payload[0], nesprotocol::CODEC_AV1);
        assert_eq!(payload[1], nesprotocol::RC_KEEP);
        assert_eq!(payload.len(), 6);
    }

    #[test]
    fn a_depth_is_carried_when_it_is_asked_for() {
        let (payload, said) = EncodeRequest {
            depth: Some(nesprotocol::DEPTH_10),
            ..Default::default()
        }
        .payload()
        .unwrap();
        assert_eq!(payload.len(), 7);
        assert_eq!(payload[6], nesprotocol::DEPTH_10);
        assert_eq!(said, "10-bit");
    }

    /// Asking for nothing sends nothing, rather than a message that means
    /// "keep everything" and still counts as a client taking manual control.
    #[test]
    fn asking_for_nothing_sends_nothing() {
        assert!(EncodeRequest::default().payload().is_none());
    }
}

#[cfg(test)]
mod capability_tests {
    use super::describe_capabilities;
    use nesprotocol::{CODEC_AV1, CODEC_H264, CODEC_H265, ClientCaps, DEPTH_8, DEPTH_10};

    #[test]
    fn every_codec_is_named_even_when_it_is_missing() {
        let only_h264 = ClientCaps::empty().with(CODEC_H264, DEPTH_8);
        assert_eq!(
            describe_capabilities(only_h264),
            "AV1 no, H.265 no, H.264 8, PyroWave no"
        );
    }

    #[test]
    fn both_depths_read_as_one_entry() {
        let caps = ClientCaps::empty()
            .with(CODEC_AV1, DEPTH_8)
            .with(CODEC_AV1, DEPTH_10)
            .with(CODEC_H265, DEPTH_10)
            .with(CODEC_H264, DEPTH_8);
        assert_eq!(
            describe_capabilities(caps),
            "AV1 8+10, H.265 10, H.264 8, PyroWave no"
        );
    }

    /// A machine that decodes nothing is a real outcome - no VA-API device, or
    /// a session pinned to a decoder that handles none of this - and it should
    /// read as an answer rather than as an empty line.
    #[test]
    fn decoding_nothing_is_still_a_sentence() {
        assert_eq!(
            describe_capabilities(ClientCaps::empty()),
            "AV1 no, H.265 no, H.264 no, PyroWave no"
        );
    }
}
#[cfg(test)]
mod key_gate_tests {
    use super::should_forward_key;

    #[test]
    fn presses_go_only_while_input_reaches_the_game() {
        assert!(should_forward_key(true, true, false));
        assert!(!should_forward_key(true, false, false));
    }

    /// The alt-tab case: the key went down while playing, so the game is
    /// holding it and must be told to let go even though the gate is now shut.
    #[test]
    fn a_release_still_goes_for_a_key_the_game_is_holding() {
        assert!(should_forward_key(false, false, true));
    }

    /// The other half: a key pressed while the gate was shut was never sent,
    /// so its release must not be either.
    #[test]
    fn a_release_does_not_go_for_a_key_the_game_never_saw() {
        assert!(!should_forward_key(false, false, false));
        assert!(!should_forward_key(false, true, false));
    }
}

#[cfg(test)]
mod v4_pointer_tests {
    use super::v4_pointer_position;
    use winit::dpi::PhysicalPosition;

    #[test]
    fn an_unknown_picture_drops_the_pointer_event() {
        assert_eq!(
            v4_pointer_position(None, (1920, 1080), PhysicalPosition::new(960.0, 540.0)),
            None,
            "the surface is not assumed to be the picture"
        );
        assert_eq!(
            v4_pointer_position(
                Some((0, 720)),
                (1920, 1080),
                PhysicalPosition::new(1.0, 1.0)
            ),
            None,
            "a zero-sized picture is unknown"
        );
    }

    /// A 1080p picture in a taller surface is letterboxed; the mapping uses
    /// that picture rect, not the whole window.
    #[test]
    fn a_letterboxed_picture_maps_to_its_own_rect() {
        let picture = Some((1920, 1080));
        assert_eq!(
            v4_pointer_position(picture, (1920, 1440), PhysicalPosition::new(960.0, 720.0)),
            Some((500_000, 500_000)),
            "the picture's centre, not the window's"
        );
        assert_eq!(
            v4_pointer_position(picture, (1920, 1440), PhysicalPosition::new(960.0, 90.0)),
            Some((500_000, 0)),
            "the top bar clamps to the picture's top edge"
        );
    }

    /// A host WindowChanged publishes a new committed picture; the next event
    /// maps into the new rect without a restart.
    #[test]
    fn a_simulated_size_change_moves_the_pointer_mapping() {
        let surface = (1920, 1080);
        let position = PhysicalPosition::new(50.0, 540.0);
        let before = v4_pointer_position(Some((1280, 800)), surface, position);
        let after = v4_pointer_position(Some((1920, 1080)), surface, position);
        assert_ne!(
            before, after,
            "the 16:10 picture is pillarboxed, the 16:9 picture fills the surface"
        );
        assert_eq!(
            before.map(|(x, _)| x),
            Some(0),
            "50 px is inside the left pillar of the 1280x800 picture"
        );
        assert_eq!(
            after.map(|(x, _)| x),
            Some(26_042),
            "the same point is inside the new 1920x1080 picture"
        );
    }
}
