//! Central compositor state for nescope.
//!
//! # Design
//!
//! nescope is a **headless Wayland compositor**.  It creates a virtual output,
//! runs XWayland, and gives games a fully-functional Wayland environment.
//! Frame capture is handled by an external Vulkan interception library (similar
//! to `OBS_vkcapture`) — nescope never touches GBM, DRM, or DMA-BUF pools.
//!
//! Key differences from nestriscope (the previous proxy version):
//!
//! - No `ProxyClient` / host Wayland connection.
//! - No DMA-BUF forwarding or GBM buffer pool.
//! - Frame callbacks are driven by an internal calloop timer, not a host
//!   frame-done event.
//! - Input comes via a [`calloop::channel::Channel`] rather than being decoded
//!   from a proxy Wayland connection.

#![allow(unused)]
use std::collections::HashSet;
use std::os::fd::AsRawFd;
use std::time::Duration;

use calloop::channel::Sender;
use nesprotocol::v4::control::CaptureSources;
use nesprotocol::v4::ids::WindowId;
use nesprotocol::v4::layer_ipc::{LayerFormat, LayerMessage, LayerSurfaceKey, LayerSurfaceKind};
use smithay::desktop::utils::{
    OutputPresentationFeedback, send_frames_surface_tree,
    surface_presentation_feedback_flags_from_states, surface_primary_scanout_output,
    take_presentation_feedback_surface_tree,
};
use smithay::desktop::{PopupManager, Space, Window};
use smithay::input::pointer::CursorImageStatus;
use smithay::input::{Seat, SeatState};
use smithay::output::Output;
use smithay::reexports::calloop::{LoopHandle, LoopSignal};
use smithay::reexports::wayland_server::backend::ClientData;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Display, DisplayHandle, Resource};
use smithay::utils::{Clock, Monotonic, Point, Rectangle};
use smithay::wayland::compositor::{CompositorClientState, CompositorState};
use smithay::wayland::dmabuf::{DmabufGlobal, DmabufState};
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::pointer_constraints::PointerConstraintsState;
use smithay::wayland::presentation::PresentationState;
use smithay::wayland::presentation::Refresh;
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::selection::data_device::DataDeviceState;
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shm::ShmState;
use smithay::wayland::viewporter::ViewporterState;
use smithay::wayland::xwayland_shell::XWaylandShellState;
use smithay::xwayland::{X11Wm, XWayland, XWaylandEvent};
use wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;

use crate::focus::KeyboardFocusTarget;
use crate::hdr::HdrState;
use crate::input::InputEvent;
use crate::layer_map::{self, LayerMap, SurfaceFacts};
use crate::window_export::{self, SourceRefusal, WindowExportState};
use crate::window_ipc::{
    CatalogPublisher, WindowIdentity, identity_of, meta_from_window, window_has_overlays,
    window_has_subsurface_overlays,
};

// ---------------------------------------------------------------------------
// CalloopData — threaded through the event loop
// ---------------------------------------------------------------------------

pub struct CalloopData {
    pub state: NescopeState,
    pub display: Display<NescopeState>,
    pub loop_signal: LoopSignal,
    pub libinput: Option<smithay::reexports::input::Libinput>,
    /// The spawned game process handle (the launcher — may exit before the
    /// real game client if Steam is the launcher).
    pub game_process: Option<std::process::Child>,
    /// PID of the primary child, retained after `game_process` is consumed
    /// so we can identify when the subreaper reaps it.
    pub primary_pid: Option<i32>,
    /// Process group ID of the game (== primary_pid due to .process_group(0)).
    /// Retained separately because game_process can be consumed by reap_zombies.
    pub game_pgid: Option<i32>,
}

// ---------------------------------------------------------------------------
// Per-client data
// ---------------------------------------------------------------------------

pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _: smithay::reexports::wayland_server::backend::ClientId) {}
    fn disconnected(
        &self,
        _: smithay::reexports::wayland_server::backend::ClientId,
        _: smithay::reexports::wayland_server::backend::DisconnectReason,
    ) {
    }
}

// ---------------------------------------------------------------------------
// X11 atoms + connection
// ---------------------------------------------------------------------------

/// Gamescope-compatible X11 atoms, for focus.
///
/// Focus only. HDR used to be signalled through one of these as well, back
/// when a WSI layer inside the game reported the colour space out of band;
/// that route is gone and `wp_color_manager_v1` carries it. These remain
/// because Steam reads them to work out which window it is looking at, and
/// that is unrelated to colour.
pub struct CachedAtoms {
    pub net_active_window: u32,
    pub gamescope_focused_app: u32,
    pub gamescope_focusable_apps: u32,
    pub gamescope_focusable_windows: u32,
    pub gamescope_xwayland_server_id: u32,
    pub xa_window: u32,
    pub xa_cardinal: u32,
}

/// Secondary X11 connection dedicated to atom management and explicit
/// `SetInputFocus` calls (separate from the XWM connection).
pub struct X11InputConnection {
    pub conn: smithay::reexports::x11rb::rust_connection::RustConnection,
    pub root: u32,
    pub atoms: CachedAtoms,
}

// ---------------------------------------------------------------------------
// NescopeState — central compositor state
// ---------------------------------------------------------------------------

/// What one source write produced: the record, and whether the question behind
/// it could be asked.
struct SourcesWritten {
    /// The sources written to the catalog.
    sources: CaptureSources,
    /// The readiness probe failed, so nothing about the buffer was learned and
    /// the compositor component is the one the record already advertised.
    ///
    /// A commit must not export on this: the same ioctl fails again and the
    /// refusal would withdraw the hub's request and drop the source.
    probe_failed: bool,
}

pub struct NescopeState {
    // ── Wayland server ────────────────────────────────────────────────────
    pub display_handle: DisplayHandle,
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub shm_state: ShmState,
    /// DMA-BUF global — needed so XWayland can initialize DRI3 / GBM / glamor.
    /// nescope never renders into these buffers itself.
    pub dmabuf_state: DmabufState,
    pub dmabuf_global: DmabufGlobal,
    pub seat_state: SeatState<Self>,
    pub data_device_state: DataDeviceState,
    pub output_manager_state: OutputManagerState,
    pub xwayland_shell_state: XWaylandShellState,
    pub viewporter_state: ViewporterState,
    pub seat: Seat<Self>,
    pub space: Space<Window>,
    pub output: Output,
    pub clock: Clock<Monotonic>,
    pub presentation_state: PresentationState,
    pub held_buffer: Option<smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer>,

    // ── HDR / color management ────────────────────────────────────────────
    pub hdr: HdrState,

    // ── XWayland ──────────────────────────────────────────────────────────
    pub xwm: Option<X11Wm>,
    /// X display number (set when XWayland becomes ready).
    pub xdisplay: Option<u32>,
    /// Secondary X11 connection for atom management.
    pub x11_input_conn: Option<X11InputConnection>,
    /// Window ID of the currently focused X11 window.
    pub focused_x11_window: Option<u32>,
    /// Steam app ID of the focused game (0 = Steam itself).
    pub focused_app_id: u32,
    /// True when X11 focus needs to be re-synced on the next input event.
    pub x11_focus_needs_reset: bool,

    // ── Input ─────────────────────────────────────────────────────────────
    /// Sender half of the input channel — clone and hand to callers.
    pub input_tx: Sender<InputEvent>,
    /// Current cursor position in logical output coordinates.
    pub cursor_position: Point<f64, smithay::utils::Logical>,
    /// Cursor surface set by the client via wl_pointer.set_cursor.
    pub cursor_status: CursorImageStatus,
    /// Captured custom cursor image data (SHM pixel buffer), if available.
    pub cursor_image_data: Option<nesprotocol::input::CursorImageData>,
    /// Whether the cursor image has been sent over IPC since capture.
    pub cursor_image_sent: bool,
    /// Write half of the input IPC socket (for sending cursor updates back).
    pub ipc_write: Option<std::os::unix::net::UnixStream>,
    /// Whether the cursor has been explicitly positioned at least once.
    pub cursor_initialized: bool,
    /// Game FPS tracking: frame count since last stats send.
    pub game_frame_count: u64,
    /// Last time stats were sent.
    last_stats_time: std::time::Instant,
    /// Last cursor position sent over IPC (for change detection).
    last_sent_cursor_pos: Point<f64, smithay::utils::Logical>,
    /// Last cursor status sent over IPC.
    last_sent_cursor_status: u8,
    /// Timestamp of the last non-keyboard pointer event (for inactivity hiding).
    pub last_pointer_activity: std::time::Instant,

    pub presentation_seq: u64,

    // ── Dimensions + frame rate ───────────────────────────────────────────
    pub width: u32,
    pub height: u32,
    pub fps: u32,

    // ── Lifecycle ─────────────────────────────────────────────────────────
    pub loop_handle: LoopHandle<'static, CalloopData>,
    /// True after the game command has been spawned.
    pub game_launched: bool,
    /// Time since all mapped windows disappeared (for auto-exit).
    pub no_clients_since: Option<std::time::Instant>,

    // ── Window catalog ────────────────────────────────────────────────────
    /// The catalog and the connection that publishes it to neshub.
    ///
    /// The catalog is metadata only: no buffer and no pixel passes through
    /// here. With no hub connected this still tracks windows, so the
    /// compositor's behaviour does not depend on one being present.
    pub catalog: CatalogPublisher,
    /// The hub's buffer requests, the frames they hold, and their sequences.
    ///
    /// Separate from the catalog because it is per-request state, not metadata:
    /// a window is catalogued whether or not anyone is watching its pixels.
    pub window_export: WindowExportState,
    /// The layer surfaces the capture layers named, and the windows they name.
    ///
    /// A key can arrive before its window (a layer that loads first), so this
    /// is where the ordering is absorbed: the announcement waits here until
    /// `publish_opened` consumes it.
    pub layer_map: LayerMap,
    /// The windows whose `LayerStream` binding the hub has been told about.
    ///
    /// A binding is only sent when the `LAYER` bit turns on, and a window can
    /// hold a layer surface while an overlay keeps the bit off. A retraction
    /// must not announce the end of a binding that was never announced, so the
    /// set records what was actually sent; it is cleared when the window closes.
    pub layer_binding: HashSet<WindowIdentity>,
    /// The xdg popups a client has created, tracked by Smithay so a mapped one
    /// can be seen as an overlay of its toplevel.
    ///
    /// Smithay's `PopupManager` is a plain tracker in 0.7 — not a global and not
    /// a handler — so this is the whole registration.
    pub popups: PopupManager,
}

// ---------------------------------------------------------------------------
// Constructor
// ---------------------------------------------------------------------------

impl NescopeState {
    /// Create the compositor state and register all Wayland globals.
    ///
    /// Returns `(state, input_tx)` where `input_tx` is the sender that callers
    /// use to inject [`InputEvent`]s from any thread.
    pub fn new(
        display_handle: DisplayHandle,
        loop_handle: LoopHandle<'static, CalloopData>,
        width: u32,
        height: u32,
        fps: u32,
        hdr: bool,
        render_device: Option<String>,
        catalog: CatalogPublisher,
    ) -> (Self, Sender<InputEvent>) {
        let compositor_state = CompositorState::new::<Self>(&display_handle);
        let xdg_shell_state = XdgShellState::new::<Self>(&display_handle);
        let shm_state = ShmState::new::<Self>(&display_handle, vec![]);
        let data_device_state = DataDeviceState::new::<Self>(&display_handle);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&display_handle);
        let xwayland_shell_state = XWaylandShellState::new::<Self>(&display_handle);
        let viewporter_state = ViewporterState::new::<Self>(&display_handle);
        RelativePointerManagerState::new::<Self>(&display_handle);
        PointerConstraintsState::new::<Self>(&display_handle);

        // Seat: keyboard + pointer.
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&display_handle, "nescope");
        seat.add_keyboard(Default::default(), 200, 25)
            .expect("Failed to add keyboard");
        seat.add_pointer();

        // Virtual output — physical size assumes 96 DPI.
        let phys_w_mm = (width as f64 * 25.4 / 96.0) as i32;
        let phys_h_mm = (height as f64 * 25.4 / 96.0) as i32;
        let output = Output::new(
            "nescope-virtual".into(),
            smithay::output::PhysicalProperties {
                size: (phys_w_mm, phys_h_mm).into(),
                subpixel: smithay::output::Subpixel::Unknown,
                make: "nescope".into(),
                model: "Virtual".into(),
            },
        );
        let mode = smithay::output::Mode {
            size: (width as i32, height as i32).into(),
            refresh: (fps * 1_000) as i32,
        };
        output.change_current_state(Some(mode), None, None, Some((0, 0).into()));
        output.set_preferred(mode);
        output.create_global::<Self>(&display_handle);

        let mut space = Space::default();
        space.map_output(&output, (0, 0));

        let clock = Clock::new();
        let presentation_state = PresentationState::new::<Self>(&display_handle, clock.id() as _);

        // DMA-BUF global — required so XWayland can set up DRI3/GBM/glamor.
        // nescope itself never touches the buffers; it just accepts everything.
        let (dmabuf_state, dmabuf_global) =
            build_dmabuf_global::<Self>(&display_handle, render_device.as_deref());

        // Colour management, when asked for.
        let hdr_state = HdrState::new(&display_handle, hdr);

        // Input channel — the Sender is returned to the caller.
        let (input_tx, input_rx) = calloop::channel::channel::<InputEvent>();

        // Register the input channel as a calloop event source.
        // Events are dispatched synchronously in the idle callback via
        // the CalloopData state.
        loop_handle
            .insert_source(input_rx, |event, _, data| {
                if let calloop::channel::Event::Msg(ev) = event {
                    crate::input::process_input(ev, &mut data.state);
                }
            })
            .expect("Failed to register input channel");

        let state = Self {
            display_handle,
            compositor_state,
            xdg_shell_state,
            shm_state,
            dmabuf_state,
            dmabuf_global,
            seat_state,
            data_device_state,
            output_manager_state,
            xwayland_shell_state,
            viewporter_state,
            seat,
            space,
            output,
            clock,
            presentation_state,
            held_buffer: None,
            hdr: hdr_state,
            xwm: None,
            xdisplay: None,
            x11_input_conn: None,
            focused_x11_window: None,
            focused_app_id: 0,
            x11_focus_needs_reset: false,
            input_tx: input_tx.clone(),
            cursor_position: Point::from((0.0f64, 0.0f64)),
            cursor_status: CursorImageStatus::default_named(),
            cursor_image_data: None,
            cursor_image_sent: false,
            ipc_write: None,
            cursor_initialized: false,
            game_frame_count: 0,
            last_stats_time: std::time::Instant::now(),
            last_sent_cursor_pos: Point::from((-1.0f64, -1.0f64)),
            last_sent_cursor_status: 0xFF,
            last_pointer_activity: std::time::Instant::now(),
            presentation_seq: 0,
            width,
            height,
            fps,
            loop_handle,
            game_launched: false,
            no_clients_since: None,
            catalog,
            window_export: WindowExportState::new(),
            layer_map: LayerMap::new(),
            layer_binding: HashSet::new(),
            popups: PopupManager::default(),
        };

        (state, input_tx)
    }

    // -----------------------------------------------------------------------
    // XWayland
    // -----------------------------------------------------------------------

    /// Spawn XWayland and register its calloop event source.
    pub fn init_xwayland(
        &mut self,
        loop_handle: &LoopHandle<'static, CalloopData>,
        display: Option<u32>,
    ) {
        let (xwayland, client) = XWayland::spawn(
            &self.display_handle,
            display,
            std::iter::empty::<(String, String)>(),
            true,
            std::process::Stdio::null(), // XWayland stdout (very noisy)
            std::process::Stdio::null(), // XWayland stderr (very noisy)
            |_| {},
        )
        .expect("Failed to spawn XWayland");

        let ret = loop_handle.insert_source(xwayland, move |event, _, data| match event {
            XWaylandEvent::Ready {
                x11_socket,
                display_number,
                ..
            } => {
                tracing::info!("XWayland ready on :{display_number}");
                let xwm =
                    X11Wm::start_wm(data.state.loop_handle.clone(), x11_socket, client.clone())
                        .expect("Failed to start X11 WM");
                data.state.xwm = Some(xwm);
                data.state.xdisplay = Some(display_number);
                NescopeState::open_x11_input_conn(data, display_number);
            }
            XWaylandEvent::Error => {
                // The game launch waits for a display number, so a dead
                // XWayland means it will never start. Nothing downstream can
                // notice that: the auto-exit path keys off a game having been
                // launched, so without stopping here nescope would poll
                // forever with no game and no reason given.
                tracing::error!("XWayland crashed at startup — cannot run a game without it");
                data.loop_signal.stop();
            }
        });

        if let Err(e) = ret {
            tracing::error!("Failed to insert XWayland event source: {e}");
        }
    }

    fn open_x11_input_conn(data: &mut CalloopData, display_number: u32) {
        use smithay::reexports::x11rb::connection::Connection as _;
        use smithay::reexports::x11rb::rust_connection::RustConnection;

        let display_str = format!(":{display_number}");
        match RustConnection::connect(Some(&display_str)) {
            Ok((conn, screen_num)) => {
                let root = conn.setup().roots[screen_num].root;
                let atoms = CachedAtoms {
                    net_active_window: intern_atom(&conn, b"_NET_ACTIVE_WINDOW"),
                    gamescope_focused_app: intern_atom(&conn, b"GAMESCOPE_FOCUSED_APP"),
                    gamescope_focusable_apps: intern_atom(&conn, b"GAMESCOPE_FOCUSABLE_APPS"),
                    gamescope_focusable_windows: intern_atom(&conn, b"GAMESCOPE_FOCUSABLE_WINDOWS"),
                    gamescope_xwayland_server_id: intern_atom(
                        &conn,
                        b"GAMESCOPE_XWAYLAND_SERVER_ID",
                    ),
                    xa_window: intern_atom(&conn, b"WINDOW"),
                    xa_cardinal: intern_atom(&conn, b"CARDINAL"),
                };

                if data.state.hdr.enabled {
                    data.state
                        .set_gamescope_atoms(&conn, root, &atoms, display_number);
                }

                data.state.x11_input_conn = Some(X11InputConnection { conn, root, atoms });
                tracing::debug!("X11 input connection opened on :{display_number}");
            }
            Err(e) => tracing::warn!("Failed to open X11 input connection: {e}"),
        }
    }

    /// Write the gamescope-compatible X11 root window properties.
    ///
    /// These say which application has focus and what could take it, which is
    /// what Steam looks for. Nothing here concerns colour.
    pub fn set_gamescope_atoms(
        &self,
        conn: &smithay::reexports::x11rb::rust_connection::RustConnection,
        root: u32,
        atoms: &CachedAtoms,
        display_number: u32,
    ) {
        use smithay::reexports::x11rb::connection::Connection;
        use smithay::reexports::x11rb::protocol::xproto::{AtomEnum, PropMode};
        use smithay::reexports::x11rb::wrapper::ConnectionExt as _;

        let replace = PropMode::REPLACE;
        let cardinal = AtomEnum::CARDINAL;

        // XWayland server ID — always 0 for a standalone compositor.
        let _ = conn.change_property32(
            replace,
            root,
            atoms.gamescope_xwayland_server_id,
            cardinal,
            &[0u32],
        );
        let _ = conn.change_property32(
            replace,
            root,
            atoms.gamescope_focused_app,
            cardinal,
            &[0u32],
        );
        let _ = conn.flush();
        tracing::debug!("Set gamescope atoms on display :{display_number}");
    }

    // -----------------------------------------------------------------------
    // Resize
    // -----------------------------------------------------------------------

    /// Apply a new output resolution (e.g. from a runtime resize request).
    #[allow(unused)]
    pub fn apply_resize(&mut self, width: u32, height: u32) {
        tracing::info!("Applying resize: {width}x{height}");
        self.width = width;
        self.height = height;

        let mode = smithay::output::Mode {
            size: (width as i32, height as i32).into(),
            refresh: (self.fps * 1_000) as i32,
        };
        self.output
            .change_current_state(Some(mode), None, None, None);

        for window in self.space.elements().cloned().collect::<Vec<_>>() {
            if let Some(tl) = window.toplevel() {
                tl.with_pending_state(|s| {
                    s.size = Some((width as i32, height as i32).into());
                });
                tl.send_pending_configure();
            }
            if let Some(x11) = window.x11_surface() {
                let geo = Rectangle::new((0, 0).into(), (width as i32, height as i32).into());
                if let Err(e) = x11.configure(geo) {
                    tracing::warn!("Failed to reconfigure X11 window on resize: {e}");
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Window catalog
    // -----------------------------------------------------------------------

    /// Catalogue a window on its first map.
    ///
    /// `primary` is both the catalog's focus hint and the window's `focused`
    /// flag. The caller reads it from the seat rather than assuming a map took
    /// focus: for X11 the new window may lose focus determination to a game
    /// window that was already mapped.
    pub(crate) fn publish_opened(&mut self, window: &Window, primary: bool) {
        let Some(identity) = identity_of(window) else {
            return;
        };
        let meta = meta_from_window(window, (self.width, self.height), primary);
        self.catalog.open(&identity, meta, primary);
        // A capture layer can load before the window it belongs to: the
        // announcement has been waiting in the map, and this is the moment its
        // window exists.
        self.adopt_pending_layer_surfaces(window, &identity);
    }

    /// Re-read a window's metadata and publish it if a field changed.
    ///
    /// `focused` comes from the caller because a focus change is not a commit
    /// and a commit is not a focus change; the caller knows which event it is
    /// handling.
    pub(crate) fn publish_changed(&mut self, window: &Window, focused: bool) {
        let Some(identity) = identity_of(window) else {
            return;
        };
        let meta = meta_from_window(window, (self.width, self.height), focused);
        self.catalog.refresh(&identity, meta, false);
    }

    /// Remove a window from the catalog. Safe to call more than once.
    pub(crate) fn publish_closed(&mut self, window: &Window) {
        if let Some(identity) = identity_of(window) {
            self.close_window(&identity);
        }
    }

    /// Remove a window the caller only has an identity for.
    pub(crate) fn publish_closed_identity(&mut self, identity: &WindowIdentity) {
        self.close_window(identity);
    }

    /// Close a window: catalog entry, buffer request, holds and sequence.
    ///
    /// A closed id is retired, so nothing may survive against it — a held
    /// `wl_buffer` on a window that no longer exists would keep a client's
    /// buffer alive for an ack that can never arrive.
    pub(crate) fn close_window(&mut self, identity: &WindowIdentity) {
        if let Some(window) = self.catalog.window_id(identity) {
            self.window_export.close(window);
        }
        // The layer mappings go with the window. No `LayerGone` is sent: the
        // `Closed` below retires the id, and a message about a window the hub
        // has been told is gone would name an id nothing answers to.
        self.layer_map.forget_window(identity);
        self.layer_binding.remove(identity);
        self.catalog.close(identity);
    }

    /// A window that stopped being presented: no source, and nothing else.
    ///
    /// The catalog entry stays (the design keeps a hidden window listed), but
    /// it must not claim a compositor source: a subscription to an entry whose
    /// buffer nobody can see is refused with `CAPTURE_UNAVAILABLE`, and that
    /// refusal is only honest while `sources` says `NONE`. Any request stays —
    /// an X11 client unmaps and remaps on fullscreen and minimise, and a remap
    /// should not need a new request.
    ///
    /// An outstanding hold also stays. The hub may still be importing the frame
    /// it has not acknowledged, and this is a real renderer `Buffer` hold: the
    /// last drop sends `wl_buffer.release`. Ending it here would tell the client
    /// it may draw over a frame somebody is reading, which is the tearing the
    /// hold exists to prevent. Holds end on an ack, a cancel, a close or hub
    /// death, and nowhere else.
    pub(crate) fn publish_window_hidden(&mut self, window: &Window) {
        let Some(identity) = identity_of(window) else {
            return;
        };
        let Some(id) = self.catalog.window_id(&identity) else {
            return;
        };
        let held = self.window_export.hide(id);
        if !held.is_empty() {
            tracing::debug!(
                window = id,
                held = held.len(),
                ?held,
                "window hidden while frames are unacknowledged; keeping their buffers held"
            );
        }
        // A window with no compositor buffer can still be shown by its layer:
        // hiding the window does not destroy the swapchain the layer reads, so
        // the layer source survives — unless an overlay suppresses it, which is
        // the same rule every other writer uses. Without either there is
        // nothing to capture.
        let sources = layer_map::compose_sources(
            CaptureSources::NONE,
            self.layer_map.has_layer(&identity),
            window_has_overlays(window),
        );
        self.catalog.set_sources(&identity, sources);
    }

    /// The mapped window the catalog gave `id`, if any.
    ///
    /// The catalog is keyed by [`WindowIdentity`] and the wire by [`WindowId`];
    /// this is the one reverse lookup, over the windows currently in the space.
    pub(crate) fn window_by_id(&self, id: WindowId) -> Option<Window> {
        self.space
            .elements()
            .find(|window| {
                identity_of(window).and_then(|identity| self.catalog.window_id(&identity))
                    == Some(id)
            })
            .cloned()
    }

    /// Record the hub's request for `id`.
    pub(crate) fn record_buffer_request(&mut self, id: WindowId) {
        self.window_export.request(id);
    }

    /// Re-send a window's layer binding to the hub.
    ///
    /// `LayerStream` is a pid binding, not a source claim, and it is the only
    /// message that carries it. A hub that has asked for the window after a
    /// re-subscribe must not be left depending on the one datagram that was
    /// queued when the layer bit turned on.
    pub(crate) fn rebind_layer_stream(&mut self, id: WindowId) {
        // An unmapped window is not in `space`; its catalog entry is the only
        // identity it still has, and the layer map holds the binding by that
        // identity.
        let Some(identity) = self.catalog.identity(id).cloned() else {
            return;
        };
        if let Some((pid, format)) = self.layer_map.layer_binding(&identity) {
            self.catalog.announce_layer(&identity, pid, format);
            self.layer_binding.insert(identity);
        }
    }

    /// Offer the buffer the window already shows, without waiting for a commit.
    ///
    /// A commit is what normally drives [`publish_committed_buffer`], but a
    /// window that is idle — a terminal waiting for input, a paused game — may
    /// not commit again for minutes. The request is the only moment the
    /// compositor learns somebody wants this window, so the buffer already
    /// committed is offered here: the source cache answers without an ioctl
    /// when it is the same buffer, and a window with no buffer or no usable
    /// source simply waits for its next commit.
    pub(crate) fn publish_existing_buffer(&mut self, id: WindowId) -> bool {
        let Some(window) = self.window_by_id(id) else {
            return false;
        };
        self.publish_committed_buffer(&window);
        true
    }

    /// Write a window's record from the compositor answer and the layer map,
    /// without exporting a frame.
    ///
    /// One composition rule (`compose_sources`) decides the sources, so no
    /// writer can drop the layer bit or keep it behind an overlay. The
    /// compositor answer comes from the buffer probe; when the probe *fails*,
    /// nothing about the buffer was learned, so the compositor component is
    /// the one the record already advertises — but the layer bit is recomposed
    /// regardless, because a retraction must never be skipped by a probe error.
    ///
    /// The failure is reported to the caller as well as absorbed here. A commit
    /// that could not ask the question must not then try to *export*: the same
    /// ioctl fails again, and the export path's refusal withdraws the hub's
    /// request and drops the source, turning a transient `EIO` into a lost
    /// session.
    ///
    /// `LayerStream` is a pid binding, not a source claim: it is sent here
    /// whenever the layer bit turns on (a surface appearing, a popup closing),
    /// so the hub learns whose frames carry the window at the moment the
    /// catalog says it can be captured from the layer.
    fn write_sources(
        &mut self,
        window: &Window,
        buffer: Option<&smithay::backend::renderer::utils::Buffer>,
    ) -> Option<SourcesWritten> {
        let identity = identity_of(window)?;
        self.write_record(
            &identity,
            buffer,
            window_has_overlays(window),
            window_has_subsurface_overlays(window),
        )
    }

    /// [`Self::write_sources`] with the window's facts already read.
    ///
    /// Split out so the commit policy — probe, compose, bind — can be driven
    /// without a live `Window`; a `Window` only exists once a client has mapped
    /// something, and the policy is what must not regress.
    fn write_record(
        &mut self,
        identity: &WindowIdentity,
        buffer: Option<&smithay::backend::renderer::utils::Buffer>,
        has_overlays: bool,
        composite_overlays: bool,
    ) -> Option<SourcesWritten> {
        let id = self.catalog.window_id(identity)?;
        let current = self
            .catalog
            .sources(identity)
            .unwrap_or(CaptureSources::NONE);
        let has_layer = self.layer_map.has_layer(identity);

        let mut probe_failed = false;
        let compositor = match self
            .window_export
            .sources_for(id, buffer, composite_overlays)
        {
            Ok(sources) => sources,
            Err(SourceRefusal::ProbeFailed(error)) => {
                tracing::debug!(
                    window = id,
                    %error,
                    "readiness probe failed; keeping the compositor source for now"
                );
                probe_failed = true;
                current.without(CaptureSources::LAYER)
            }
            Err(refusal) => {
                if current.intersects(CaptureSources::COMPOSITOR) {
                    tracing::debug!(
                        window = id,
                        %refusal,
                        "window is no longer a compositor source"
                    );
                }
                CaptureSources::NONE
            }
        };

        let sources = layer_map::compose_sources(compositor, has_layer, has_overlays);
        let layer_turned_on =
            sources.contains(CaptureSources::LAYER) && !current.contains(CaptureSources::LAYER);
        self.catalog.set_sources(identity, sources);
        if layer_turned_on && let Some((pid, format)) = self.layer_map.layer_binding(identity) {
            tracing::debug!(
                window = id,
                pid,
                ?sources,
                "the layer bit is on; binding the window to the layer's process"
            );
            self.catalog.announce_layer(identity, pid, format);
            // Remembered so a retraction only sends `LayerGone` to a hub that
            // was actually told about this window's binding.
            self.layer_binding.insert(identity.clone());
        }
        Some(SourcesWritten {
            sources,
            probe_failed,
        })
    }

    /// Re-publish a window's metadata and sources without exporting a frame.
    ///
    /// A layer surface appearing, a popup mapping or a popup closing changes
    /// what the catalog says about a window, not what the client has committed.
    /// A real commit remains the only thing that offers a frame.
    pub(crate) fn publish_sources_only(&mut self, window: &Window) {
        let focused = self.window_has_keyboard_focus(window);
        self.publish_changed(window, focused);
        let buffer = window_export::committed_buffer(window);
        self.write_sources(window, buffer.as_ref());
    }

    /// Re-read a window's committed buffer, publish its sources, and export one
    /// frame when the hub has asked for that window.
    ///
    /// This is the whole export policy in one place:
    ///
    /// - the source set is [`Self::write_sources`]'s: a committed DMA-BUF with
    ///   no covered overlay, plus `LAYER` when a layer names the window;
    /// - a frame is exported only for a requested window with a `COMPOSITOR`
    ///   source, and only when the previous frame has been acknowledged (the
    ///   ack is the backpressure);
    /// - the frame's renderer `Buffer` is held until that ack, so the client is
    ///   not told it may reuse the buffer while the hub is still reading it.
    ///
    /// A window whose buffer cannot be a source keeps its catalog entry and
    /// loses the `COMPOSITOR` source. Its outstanding hold is **not** touched
    /// here: only an ack, a cancel, a close or the window going hidden ends a
    /// hold. Dropping one on a commit would release a buffer the hub is still
    /// reading, which is the whole point of holding it.
    ///
    /// A window that fails to *export* keeps the sources it has — including
    /// `LAYER` — and loses its request: retrying a buffer the kernel will not
    /// fence would log once per commit and never succeed. The hub can ask
    /// again. Frames already exported keep their holds: the refusal says
    /// nothing about frames the hub may still be reading, only about the one
    /// that could not be made.
    pub(crate) fn publish_committed_buffer(&mut self, window: &Window) {
        let Some(identity) = identity_of(window) else {
            return;
        };
        let buffer = window_export::committed_buffer(window);
        self.publish_commit(
            &identity,
            buffer.as_ref(),
            window_has_overlays(window),
            window_has_subsurface_overlays(window),
        );
    }

    /// The commit path with the window's facts already read.
    ///
    /// Split from [`Self::publish_committed_buffer`] so the export policy can be
    /// driven without a live `Window` — the one thing a test cannot build, and
    /// the place a transient probe failure must not turn into a lost stream.
    fn publish_commit(
        &mut self,
        identity: &WindowIdentity,
        buffer: Option<&smithay::backend::renderer::utils::Buffer>,
        has_overlays: bool,
        composite_overlays: bool,
    ) {
        let Some(id) = self.catalog.window_id(identity) else {
            return;
        };
        let Some(written) = self.write_record(identity, buffer, has_overlays, composite_overlays)
        else {
            return;
        };

        // The readiness question could not be asked, so it must not be answered
        // by *doing* the export: the same fence ioctl would fail, and the
        // export path's refusal withdraws the hub's request and drops the
        // source — a transient `EIO` turning into a lost stream, which is the
        // one thing `ProbeFailed` exists to prevent. The record is written; the
        // next commit asks again.
        if written.probe_failed {
            return;
        }

        // Only a compositor buffer can be exported here. A layer-only window
        // has no frame this path may read; its pixels arrive on the layer IPC.
        if !written.sources.contains(CaptureSources::COMPOSITOR) {
            return;
        }

        let Some(buffer) = buffer else {
            return;
        };
        if !self.window_export.is_requested(id) || self.window_export.is_full(id) {
            return;
        }

        // Peek, not reserve: a frame the kernel refuses must not burn a
        // sequence, because the hub has never seen that number.
        let Some(seq) = self.window_export.next_seq(id) else {
            // Every sequence this window may use has been sent. Reusing one
            // would let the hub ack the wrong frame, so the window stops
            // exporting. Only the request is withdrawn: frames already sent
            // stay held until the hub acks them.
            tracing::warn!(
                window = id,
                "window frame sequence exhausted — stopping its export"
            );
            self.window_export.cancel_request(id);
            return;
        };

        match window_export::export_buffer(id, seq, buffer) {
            Ok((frame, fds)) => {
                let raw: Vec<std::os::fd::RawFd> = fds.iter().map(|fd| fd.as_raw_fd()).collect();
                if !self.catalog.send_frame(frame, &raw) {
                    // The frame did not reach the hub, so nothing may be held
                    // for it: `hold` was not called and the sequence is intact.
                    // If the hub is gone rather than merely behind, its requests
                    // and holds go with it; a full socket keeps them, and the
                    // next commit offers another frame.
                    if !self.catalog.is_connected() {
                        self.window_export.cancel_all();
                    }
                    return;
                }
                tracing::trace!(
                    window = id,
                    seq,
                    planes = raw.len() - 1,
                    "exported a window buffer"
                );
                let held = self.window_export.hold(id, seq, buffer.clone());
                if !held {
                    // The capacity check above makes this impossible on the
                    // single-threaded export path; if it ever happens, a frame
                    // was sent whose buffer is not held. Say so loudly in
                    // release and fail the debug build, because the hub may
                    // release that buffer under an importer.
                    tracing::warn!(
                        window = id,
                        seq,
                        "exported frame was not held: the hold ring is full"
                    );
                }
                debug_assert!(
                    held,
                    "publish_commit checked capacity before exporting, so a refused hold is a bug"
                );
            }
            Err(error) => {
                // The availability probe passed and the export still failed:
                // the fence went away between the two calls, or a plane could
                // not be duplicated. No frame without its fence may be sent.
                tracing::warn!(
                    window = id,
                    %error,
                    "window buffer export refused — the window is not a compositor source"
                );
                // Withdraw only the request: the frames already exported are
                // still in the hub's hands and must keep their holds.
                self.window_export.cancel_request(id);
                self.publish_export_refusal(identity, has_overlays);
            }
        }
    }

    /// The record an export refusal leaves.
    ///
    /// The buffer is not a compositor source — the probe passed and the export
    /// still failed — but the window may still be captured from its layer, so
    /// the composed record is kept rather than dropped to `NONE`.
    fn publish_export_refusal(&mut self, identity: &WindowIdentity, has_overlays: bool) {
        let sources = layer_map::compose_sources(
            CaptureSources::NONE,
            self.layer_map.has_layer(identity),
            has_overlays,
        );
        self.catalog.set_sources(identity, sources);
    }

    /// Make a window the catalog's primary hint, when it is catalogued.
    pub(crate) fn publish_primary(&mut self, window: &Window) {
        if let Some(identity) = identity_of(window) {
            self.catalog.set_primary(Some(&identity));
        }
    }

    // -----------------------------------------------------------------------
    // Layer surfaces
    // -----------------------------------------------------------------------

    /// A capture layer announced a native surface, or that one is gone.
    ///
    /// This is the one statement the layer registry source makes: the server
    /// owns the socket and the kernel owns the pid, and every consequence of
    /// the announcement is here.
    pub(crate) fn note_layer_surface(&mut self, pid: u32, message: LayerMessage) {
        match message {
            LayerMessage::Added(key) => self.layer_surface_added(pid, key),
            LayerMessage::Removed(key) => self.layer_surface_removed(pid, key),
            LayerMessage::Format(key, format) => self.layer_surface_formatted(pid, key, format),
        }
    }

    /// A surface now exists: attribute it to its window, or keep it pending.
    ///
    /// The key resolves against the windows currently in the space — by
    /// `(protocol id, client pid)` for a Wayland surface, by window id for an
    /// X11 one. A surface whose window is not mapped yet is kept, not dropped:
    /// a layer that loads before the window opens is the normal case for a
    /// launcher that creates its swapchain early.
    fn layer_surface_added(&mut self, pid: u32, key: LayerSurfaceKey) {
        if let Some(identity) = self.layer_map.note(pid, key) {
            // Announced again for a window that is already attributed. The
            // sources are already what they should be; recomputing is how a
            // record that predates this announcement stops being stale.
            self.publish_layer_sources(&identity);
            return;
        }
        let Some(identity) = self.resolve_layer_key(pid, key) else {
            tracing::debug!(
                pid,
                ?key,
                "layer surface announced before its window; keeping it pending"
            );
            return;
        };
        if self.layer_map.resolve(pid, key, &identity).is_some() {
            self.publish_layer_sources(&identity);
        }
    }

    /// A surface is gone: retract the layer source it named, if any.
    fn layer_surface_removed(&mut self, pid: u32, key: LayerSurfaceKey) {
        let Some(identity) = self.layer_map.forget(pid, key) else {
            tracing::debug!(pid, ?key, "layer surface removed before it named a window");
            return;
        };
        self.publish_layer_retraction(&identity);
    }

    /// A surface's encoder announced the picture its frames carry.
    ///
    /// This is what makes a named surface a layer *source*: `Added` said the
    /// surface exists, but not what the bytes are. A window that was not
    /// advertised before is advertised now, which re-emits its `Changed` and
    /// sends the first `LayerStream`. A layer that re-inits announces again:
    /// the binding's picture moves with it, and a hub holding the old entry is
    /// told the new one so a re-subscribe sees a picture that matches the
    /// frames.
    fn layer_surface_formatted(&mut self, pid: u32, key: LayerSurfaceKey, format: LayerFormat) {
        if !self.layer_map.set_format(pid, key, format) {
            return;
        }
        let Some(identity) = self.layer_map.identity_for(pid, key) else {
            // The surface is still waiting for its window. The format is kept
            // with the key; `publish_layer_sources` will find it when the
            // window opens.
            tracing::debug!(
                pid,
                ?key,
                ?format,
                "a layer format arrived before its window; keeping it pending"
            );
            return;
        };
        let bound_before = self.layer_binding.contains(&identity);
        self.publish_layer_sources(&identity);
        if bound_before && let Some((pid, format)) = self.layer_map.layer_binding(&identity) {
            // The picture changed under a binding the hub already holds. The
            // catalog record did not move (`LAYER` was already set), so the
            // binding itself is what has to say the stream is different.
            self.catalog.announce_layer(&identity, pid, format);
        }
    }

    /// A client that announced layer surfaces has left.
    ///
    /// Its pending announcements can never resolve — the window they name would
    /// have to open in a process that is gone — and its mappings name windows
    /// whose layer frames have stopped. Both go, and every window it named is
    /// recomputed; the ones that lost their last key stop advertising `LAYER`.
    pub(crate) fn forget_layer_peer(&mut self, pid: u32) {
        for identity in self.layer_map.forget_pid(pid) {
            tracing::debug!(
                ?identity,
                pid,
                "layer registry — a departed client's keys are gone"
            );
            self.publish_layer_retraction(&identity);
        }
    }

    /// Recompute a window's record and retract the binding if the last key went.
    ///
    /// The record is written before `LayerGone` so a hub that acts on the
    /// message cannot see a catalog that still advertises `LAYER`. The binding
    /// is retracted only if it was announced: a window whose layer surface was
    /// suppressed by an overlay never produced a `LayerStream`, and a
    /// `LayerGone` for it would name a binding the hub never had.
    fn publish_layer_retraction(&mut self, identity: &WindowIdentity) {
        self.publish_layer_sources(identity);
        if !self.layer_map.has_layer(identity) && self.take_layer_binding(identity) {
            // The window stays catalogued; only the layer attribution ends. A
            // close needs no such message — `Closed` already retires the id.
            self.catalog.announce_layer_gone(identity);
        }
    }

    /// Take the window's announced layer binding, if there is one.
    ///
    /// `LayerGone` is only honest for a binding the hub was told about: a
    /// window whose layer bit an overlay suppressed never had a `LayerStream`
    /// sent, and retracting it would name a binding that never existed.
    fn take_layer_binding(&mut self, identity: &WindowIdentity) -> bool {
        self.layer_binding.remove(identity)
    }

    /// Recompute a window's sources after its layer mapping moved.
    ///
    /// The compositor decision is unchanged by a layer surface, so this reuses
    /// the commit path's probe (which answers from its cache for the same
    /// buffer) and writes the record without exporting: a layer surface
    /// appearing or vanishing is not a frame.
    ///
    /// A window that is catalogued but not in the space — an unmapped X11
    /// window, a toplevel whose entry has not closed yet — has no surface to
    /// probe and no buffer to export, so its compositor component is `NONE`.
    /// Writing that is what keeps a retraction from leaving `LAYER` in a record
    /// nobody will refresh until the window comes back.
    fn publish_layer_sources(&mut self, identity: &WindowIdentity) {
        match self.window_by_identity(identity) {
            Some(window) => {
                let buffer = window_export::committed_buffer(&window);
                if let Some(written) = self.write_sources(&window, buffer.as_ref()) {
                    tracing::debug!(
                        ?identity,
                        sources = ?written.sources,
                        "a window's layer sources were recomputed"
                    );
                }
            }
            None => {
                // No overlays can be observed without a surface; the layer bit
                // is the whole answer, and an overlay on a window that is not
                // mapped cannot be presented anyway.
                let had_layer = self
                    .catalog
                    .sources(identity)
                    .is_some_and(|sources| sources.intersects(CaptureSources::LAYER));
                let sources = layer_map::compose_sources(
                    CaptureSources::NONE,
                    self.layer_map.has_layer(identity),
                    false,
                );
                self.catalog.set_sources(identity, sources);
                // An unmapped layer-only window still has a pid and a picture:
                // a binding must be announced even though there is no surface
                // to write through. This is the X11-unmap re-announce path.
                if !had_layer
                    && sources.intersects(CaptureSources::LAYER)
                    && let Some((pid, format)) = self.layer_map.layer_binding(identity)
                {
                    self.catalog.announce_layer(identity, pid, format);
                    self.layer_binding.insert(identity.clone());
                }
            }
        }
    }

    /// Consume the announcements that were waiting for a window that just
    /// opened.
    fn adopt_pending_layer_surfaces(&mut self, window: &Window, identity: &WindowIdentity) {
        let Some(facts) = self.surface_facts(window) else {
            return;
        };
        let mut adopted = false;
        for (pid, key) in self.layer_map.pending_naming(&facts) {
            if self.layer_map.take_resolved(pid, key, identity).is_some() {
                tracing::debug!(
                    pid,
                    ?key,
                    "a layer surface announced before its window is now attributed"
                );
                adopted = true;
            }
        }
        if adopted {
            self.publish_layer_sources(identity);
        }
    }

    /// The window a layer key names, if it is mapped.
    fn resolve_layer_key(&self, pid: u32, key: LayerSurfaceKey) -> Option<WindowIdentity> {
        let windows: Vec<SurfaceFacts> = self
            .space
            .elements()
            .filter_map(|window| self.surface_facts(window))
            .collect();
        layer_map::resolve_in(pid, key, windows)
    }

    /// What a mapped window says about the surface a layer key could name.
    ///
    /// A Wayland surface's pid is its client's credential pid — the same fact
    /// the registry socket reports for the announcing process. An X11 window's
    /// pid is the client one the XWM recorded; it is not used to match, because
    /// the Wayland client here is XWayland, not the game.
    fn surface_facts(&self, window: &Window) -> Option<SurfaceFacts> {
        if let Some(toplevel) = window.toplevel() {
            let surface = toplevel.wl_surface();
            let pid = surface
                .client()
                .and_then(|client| client.get_credentials(&self.display_handle).ok())
                .and_then(|credentials| u32::try_from(credentials.pid).ok());
            return Some(SurfaceFacts {
                identity: WindowIdentity::wayland(surface),
                kind: LayerSurfaceKind::Wayland,
                id: surface.id().protocol_id(),
                pid,
            });
        }
        let x11 = window.x11_surface()?;
        Some(SurfaceFacts {
            identity: WindowIdentity::x11(x11.window_id()),
            kind: LayerSurfaceKind::X11,
            id: x11.window_id(),
            pid: x11.pid(),
        })
    }

    /// The mapped window a [`WindowIdentity`] names, if it is in the space.
    fn window_by_identity(&self, identity: &WindowIdentity) -> Option<Window> {
        self.space
            .elements()
            .find(|window| identity_of(window).as_ref() == Some(identity))
            .cloned()
    }

    /// True when the seat's keyboard focus is this window.
    pub(crate) fn window_has_keyboard_focus(&self, window: &Window) -> bool {
        match self.seat.get_keyboard().and_then(|kb| kb.current_focus()) {
            Some(KeyboardFocusTarget::Window(focused)) => &focused == window,
            Some(KeyboardFocusTarget::ProxiedX11 {
                window: focused, ..
            }) => &focused == window,
            None => false,
        }
    }

    /// Publish the focus-derived metadata of every mapped window.
    ///
    /// The catalog emits `Changed` only for windows whose record actually
    /// differs, so refreshing the whole set on a focus move costs one
    /// comparison per window and never repeats a record. Doing all of them is
    /// what clears `focused` on the window that lost focus: the handler is told
    /// who gained it, not who lost it.
    ///
    /// `None` means nothing holds focus any more. The hint is cleared with an
    /// explicit `PrimaryChanged(None)`: leaving it pointing at a window whose
    /// `focused` flag is false would make the catalog contradict itself.
    pub(crate) fn publish_focus_change(&mut self, focused: Option<&Window>) {
        let windows: Vec<Window> = self.space.elements().cloned().collect();
        for window in &windows {
            self.publish_changed(window, focused == Some(window));
        }
        match focused {
            Some(window) => self.publish_primary(window),
            None => self.catalog.set_primary(None),
        }
    }

    // -----------------------------------------------------------------------
    // X11 focus helpers
    // -----------------------------------------------------------------------

    pub(crate) fn sync_x11_focus(&mut self) {
        use smithay::reexports::x11rb::connection::Connection as _;
        use smithay::reexports::x11rb::protocol::xproto::{
            ConnectionExt as _, InputFocus, PropMode,
        };

        let Some(ref x11) = self.x11_input_conn else {
            return;
        };
        let Some(win_id) = self.focused_x11_window else {
            return;
        };

        tracing::debug!("sync_x11_focus: id:{}", win_id);

        let _ = x11.conn.set_input_focus(
            InputFocus::PARENT,
            win_id,
            smithay::reexports::x11rb::CURRENT_TIME,
        );

        let _ = x11.conn.change_property(
            PropMode::REPLACE,
            x11.root,
            x11.atoms.net_active_window,
            x11.atoms.xa_window,
            32,
            1,
            &win_id.to_ne_bytes(),
        );

        // Build focusable apps and windows lists (gamescope-compatible).
        let mut focusable_apps: Vec<u32> = Vec::new();
        let mut focusable_windows: Vec<u32> = Vec::new();

        for win in self.space.elements() {
            let Some(x11_win) = win.x11_surface() else {
                continue;
            };
            if x11_win.is_override_redirect() {
                continue;
            }

            let class = x11_win.class();
            let wapp_id: u32 = class
                .strip_prefix("steam_app_")
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| {
                    if class.eq_ignore_ascii_case("steam") {
                        769
                    } else {
                        0
                    }
                });

            if wapp_id != 0 && !focusable_apps.contains(&wapp_id) {
                focusable_apps.push(wapp_id);
            }
            focusable_windows.extend_from_slice(&[
                x11_win.window_id(),
                wapp_id,
                x11_win.pid().unwrap_or(0),
            ]);
        }

        let apps_bytes: Vec<u8> = focusable_apps
            .iter()
            .flat_map(|id| id.to_ne_bytes())
            .collect();
        let wins_bytes: Vec<u8> = focusable_windows
            .iter()
            .flat_map(|id| id.to_ne_bytes())
            .collect();

        let _ = x11.conn.change_property(
            PropMode::REPLACE,
            x11.root,
            x11.atoms.gamescope_focusable_apps,
            x11.atoms.xa_cardinal,
            32,
            focusable_apps.len() as u32,
            &apps_bytes,
        );
        let _ = x11.conn.change_property(
            PropMode::REPLACE,
            x11.root,
            x11.atoms.gamescope_focusable_windows,
            x11.atoms.xa_cardinal,
            32,
            focusable_windows.len() as u32,
            &wins_bytes,
        );

        let app_id = self.focused_app_id;
        let (app_data, app_len): (&[u8], u32) = if app_id != 0 {
            (&app_id.to_ne_bytes(), 1)
        } else {
            (&[], 0)
        };
        let _ = x11.conn.change_property(
            PropMode::REPLACE,
            x11.root,
            x11.atoms.gamescope_focused_app,
            x11.atoms.xa_cardinal,
            32,
            app_len,
            app_data,
        );

        let _ = x11.conn.flush();
        self.x11_focus_needs_reset = false;
    }

    pub(crate) fn set_keyboard_focus_to_window(&mut self, window: &Window) {
        use smithay::utils::SERIAL_COUNTER;
        let serial = SERIAL_COUNTER.next_serial();

        if let Some(x11) = window.x11_surface() {
            self.focused_x11_window = Some(x11.window_id());

            if x11.wl_surface().is_none() {
                if let Some(proxy) = self.find_xwayland_proxy_surface() {
                    let target = crate::focus::KeyboardFocusTarget::ProxiedX11 {
                        window: window.clone(),
                        proxy_surface: proxy,
                    };
                    if let Some(kb) = self.seat.get_keyboard() {
                        kb.set_focus(self, Some(target), serial);
                    }
                    self.sync_x11_focus();
                    self.x11_focus_needs_reset = true;
                    return;
                }
            }
        }

        if let Some(kb) = self.seat.get_keyboard() {
            kb.set_focus(
                self,
                Some(crate::focus::KeyboardFocusTarget::Window(window.clone())),
                serial,
            );
        }
        self.sync_x11_focus();
    }

    pub(crate) fn find_xwayland_proxy_surface(&self) -> Option<WlSurface> {
        self.space
            .elements()
            .filter_map(|w| w.x11_surface())
            .find_map(|x11| x11.wl_surface())
    }

    /// Re-evaluate focus after any window map/unmap/property-change event.
    pub(crate) fn determine_and_apply_focus(&mut self) {
        let mut game_window: Option<Window> = None;
        let mut fallback_window: Option<Window> = None;

        for win in self.space.elements() {
            if let Some(x11) = win.x11_surface() {
                if x11.is_override_redirect() {
                    continue;
                }
                let class = x11.class();
                if class.starts_with("steam_app_") {
                    game_window = Some(win.clone());
                } else {
                    fallback_window = Some(win.clone());
                }
            } else {
                // Native Wayland toplevel — treat as a game window
                // (higher priority than unknown X11 windows).
                if game_window.is_none() {
                    game_window = Some(win.clone());
                }
            }
        }

        let target = match (game_window, fallback_window) {
            (Some(g), _) => g,
            (None, Some(f)) => f,
            (None, None) => return,
        };

        // For X11 windows, check if focus actually changed.
        let new_id = target.x11_surface().map(|x| x.window_id());
        if new_id.is_some() && new_id == self.focused_x11_window && !self.x11_focus_needs_reset {
            return;
        }

        // Update app ID tracking (X11 only — native Wayland doesn't use steam class names).
        if let Some(x11) = target.x11_surface() {
            let class = x11.class();
            self.focused_app_id = class
                .strip_prefix("steam_app_")
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| {
                    if class.eq_ignore_ascii_case("steam") {
                        769
                    } else {
                        0
                    }
                });
            self.focused_x11_window = new_id;
        } else {
            // Native Wayland window — clear X11 focus state.
            self.focused_x11_window = None;
            self.focused_app_id = 0;
        }

        self.set_keyboard_focus_to_window(&target);

        // Point the pointer at the window so games receive the initial
        // enter event correctly.
        use smithay::desktop::WindowSurfaceType;
        if let Some(geo) = self.space.element_geometry(&target) {
            let loc = geo.loc.to_f64();
            if target
                .surface_under(Point::from((0.0f64, 0.0f64)), WindowSurfaceType::ALL)
                .is_some()
            {
                if let Some(pointer) = self.seat.get_pointer() {
                    let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                    let target_focus = KeyboardFocusTarget::Window(target.clone());
                    pointer.motion(
                        self,
                        Some((target_focus, loc)),
                        &smithay::input::pointer::MotionEvent {
                            location: loc,
                            serial,
                            time: self.clock.now().as_millis(),
                        },
                    );
                    pointer.frame(self);
                }
            }
        }
    }

    pub(crate) fn present_now(&mut self, root: &WlSurface, window: &Window) {
        let output = self.output.clone();
        let now = self.clock.now();
        self.presentation_seq += 1;

        let mut fb = OutputPresentationFeedback::new(&output);
        window.take_presentation_feedback(
            &mut fb,
            |_, _| Some(output.clone()),
            |_, _| wp_presentation_feedback::Kind::Vsync,
        );
        fb.presented(
            now,
            Refresh::Unknown,
            self.presentation_seq,
            wp_presentation_feedback::Kind::Vsync,
        );

        send_frames_surface_tree(root, &output, now, None, |_, _| Some(output.clone()));
    }

    pub(crate) fn send_cursor_update(&mut self) {
        use std::io::Write;
        let ipc = match self.ipc_write.as_mut() {
            Some(s) => s,
            None => return,
        };

        // Send cursor image if it hasn't been sent yet
        if let Some(ref image_data) = self.cursor_image_data {
            if !self.cursor_image_sent {
                let x = self.cursor_position.x as f32;
                let y = self.cursor_position.y as f32;
                let mut buf = Vec::with_capacity(21 + image_data.rgba.len());
                nesprotocol::input::encode_cursor_image(
                    &mut buf,
                    x,
                    y,
                    image_data.width,
                    image_data.height,
                    image_data.hotspot_x,
                    image_data.hotspot_y,
                    &image_data.rgba,
                );
                let len = buf.len() as u16;
                let _ = ipc.write_all(&len.to_le_bytes());
                let _ = ipc.write_all(&buf);
                let _ = ipc.flush();
                tracing::debug!(
                    "cursor: sent custom image {}x{} ({} bytes) pos=({:.0},{:.0})",
                    image_data.width,
                    image_data.height,
                    image_data.rgba.len(),
                    x,
                    y
                );
                self.cursor_image_sent = true;
                self.last_sent_cursor_pos = self.cursor_position;
                self.last_sent_cursor_status = nesprotocol::input::CURSOR_IMAGE;
                return;
            }
        }

        let status = match &self.cursor_status {
            CursorImageStatus::Hidden => nesprotocol::input::CURSOR_HIDDEN,
            CursorImageStatus::Named(_) => nesprotocol::input::CURSOR_NAMED,
            CursorImageStatus::Surface(_) => nesprotocol::input::CURSOR_SURFACE,
        };

        let pos_changed = (self.cursor_position.x - self.last_sent_cursor_pos.x).abs() > 0.5
            || (self.cursor_position.y - self.last_sent_cursor_pos.y).abs() > 0.5;
        let status_changed = status != self.last_sent_cursor_status;

        if !pos_changed && !status_changed {
            return;
        }

        let x = self.cursor_position.x as f32;
        let y = self.cursor_position.y as f32;

        let mut buf = Vec::with_capacity(10);
        nesprotocol::input::encode_cursor_update(&mut buf, x, y, status);

        let len = buf.len() as u16;
        let _ = ipc.write_all(&len.to_le_bytes());
        let _ = ipc.write_all(&buf);
        let _ = ipc.flush();

        self.last_sent_cursor_pos = self.cursor_position;
        self.last_sent_cursor_status = status;
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn intern_atom(
    conn: &smithay::reexports::x11rb::rust_connection::RustConnection,
    name: &[u8],
) -> u32 {
    use smithay::reexports::x11rb::protocol::xproto::ConnectionExt as _;
    conn.intern_atom(false, name)
        .map_err(Into::into)
        .and_then(|c| c.reply())
        .map(|r| r.atom)
        .unwrap_or_else(|e| {
            tracing::warn!("intern_atom({:?}): {e}", String::from_utf8_lossy(name));
            0
        })
}

/// The DMA-BUF format/modifier pairs advertised to every Wayland client.
///
/// Only [`Modifier::Linear`], deliberately. Tiled or vendor-specific modifiers
/// would hard-code one GPU's values into a list every client sees, and the hub
/// imports only linear buffers: advertising anything else would let a client
/// commit a buffer the compositor would then have to refuse, which turns a
/// source into a `NONE` catalog entry after the fact. `LINEAR` is universally
/// supported and is what the import path can actually carry.
fn dmabuf_formats() -> Vec<smithay::backend::allocator::Format> {
    use std::iter::once;

    use smithay::backend::allocator::{Format, Fourcc, Modifier};

    // alpha spelling, opaque spelling
    const PAIRS: &[(Fourcc, Fourcc)] = &[
        (Fourcc::Argb8888, Fourcc::Xrgb8888),
        (Fourcc::Abgr8888, Fourcc::Xbgr8888),
        (Fourcc::Abgr2101010, Fourcc::Xbgr2101010),
        (Fourcc::Argb2101010, Fourcc::Xrgb2101010),
        (Fourcc::Abgr16161616f, Fourcc::Xbgr16161616f),
    ];

    PAIRS
        .iter()
        .flat_map(|&(alpha, opaque)| once(alpha).chain(once(opaque)))
        .map(|code| Format {
            code,
            modifier: Modifier::Linear,
        })
        .collect()
}

/// Register the `zwp_linux_dmabuf_v1` global.
///
/// nescope does not render into DMA-BUFs itself, but XWayland needs DRI3
/// (backed by this global) for GBM/glamor initialization — without it Steam's
/// GLX initialization fails.  A v4 global with default feedback is preferred;
/// a v3 fallback is used when no render node is available.
fn build_dmabuf_global<D>(
    display: &DisplayHandle,
    render_device: Option<&str>,
) -> (DmabufState, DmabufGlobal)
where
    D: smithay::wayland::dmabuf::DmabufHandler
        + smithay::reexports::wayland_server::GlobalDispatch<
            wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
            smithay::wayland::dmabuf::DmabufGlobalData,
        > + 'static,
{
    use smithay::backend::allocator::{Format, Fourcc, Modifier};
    use smithay::wayland::dmabuf::{DmabufFeedbackBuilder, DmabufState};
    use std::os::unix::fs::MetadataExt;

    // Formats offered to clients through zwp_linux_dmabuf_v1. This list does
    // decide what pixel formats a game's Vulkan swapchain can use: Mesa's
    // Wayland WSI derives its surface formats from it, so a format missing here
    // is a format no client can select.
    //
    // Each VkFormat needs BOTH its alpha and its opaque FourCC spelling.
    // Mesa tracks those as two flags on one VkFormat -- ARGB8888 contributes
    // the alpha flag, XRGB8888 the opaque one -- and skips any format that does
    // not carry both, so advertising only the alpha variant silently drops it.
    // That is a quiet failure: the format simply never appears, with nothing
    // logged at either end.
    //
    // The 10-bit and FP16 pairs are what carry HDR. A game asks for HDR through
    // a WSI layer that injects the HDR colour spaces, but the layer re-checks
    // the requested VkFormat against the driver's own surface list and refuses
    // the swapchain outright if it is absent. So the colour space and the pixel
    // format come from two different places, and HDR needs both.
    let formats = dmabuf_formats();

    let mut dmabuf_state = DmabufState::new();

    let render_node = render_device
        .map(std::path::PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| {
            std::env::var("NESCOPE_RENDER_DEVICE")
                .ok()
                .map(std::path::PathBuf::from)
                .filter(|p| p.exists())
        })
        .or_else(|| {
            std::fs::read_dir("/dev/dri").ok().and_then(|dir| {
                dir.filter_map(|e| e.ok())
                    .find(|e| e.file_name().to_string_lossy().starts_with("renderD"))
                    .map(|e| e.path())
            })
        });

    if let Some(ref path) = render_node {
        if let Ok(meta) = std::fs::metadata(path) {
            let dev = meta.rdev();
            tracing::info!(
                "DMA-BUF: using render node {} (dev={}:{})",
                path.display(),
                libc::major(dev),
                libc::minor(dev)
            );
            if let Ok(feedback) = DmabufFeedbackBuilder::new(dev, formats.iter().copied()).build() {
                let global =
                    dmabuf_state.create_global_with_default_feedback::<D>(display, &feedback);
                return (dmabuf_state, global);
            }
        }
    } else {
        tracing::warn!(
            "No render node in /dev/dri — XWayland DRI3 will be unavailable; \
             Steam may fail with glXChooseVisual"
        );
    }

    let global = dmabuf_state.create_global::<D>(display, formats.iter().copied());
    (dmabuf_state, global)
}

#[cfg(test)]
mod tests {
    use super::dmabuf_formats;
    use smithay::backend::allocator::{Fourcc, Modifier};

    use super::*;
    use crate::catalog::WindowMeta;
    use calloop::EventLoop;
    use smithay::backend::renderer::utils::Buffer;
    use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
    use smithay::reexports::wayland_server::{Client, DataInit, Dispatch, Resource};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    /// A dispatch for the client-owned `wl_buffer` a test hands the export path.
    struct BufferDispatch;

    impl Dispatch<WlBuffer, ()> for BufferDispatch {
        fn request(
            _: &mut Self,
            _: &Client,
            _: &WlBuffer,
            _: <WlBuffer as Resource>::Request,
            _: &(),
            _: &smithay::reexports::wayland_server::DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
        }
    }

    #[derive(Debug)]
    struct BufferClient;

    impl ClientData for BufferClient {}

    /// A real renderer `Buffer`, as `committed_buffer` returns for a client that
    /// has one.
    ///
    /// A `wl_buffer` with no DMA-BUF behind it is exactly what the export path
    /// refuses, so a commit that reaches the export produces the failure a
    /// probe error must not reach.
    fn renderer_buffer() -> (Display<BufferDispatch>, Buffer) {
        let display = Display::<BufferDispatch>::new().expect("a display");
        let (client_socket, _peer) = UnixStream::pair().expect("a socketpair");
        let client = display
            .handle()
            .insert_client(client_socket, Arc::new(BufferClient))
            .expect("a client");
        let wl_buffer = client
            .create_resource::<WlBuffer, (), BufferDispatch>(&display.handle(), 1, ())
            .expect("a server-side wl_buffer");
        (display, Buffer::with_implicit(wl_buffer))
    }

    /// A headless compositor state with a live `Display` behind it.
    ///
    /// No client is connected and nothing is mapped: these tests drive the
    /// record-keeping methods directly, which is where the layer retraction
    /// rules live. The `Display` is returned because a `DisplayHandle` is only
    /// valid while its display lives.
    fn headless() -> (Display<NescopeState>, NescopeState) {
        let mut display: Display<NescopeState> = Display::new().expect("a wayland display");
        let event_loop: EventLoop<'static, CalloopData> =
            EventLoop::try_new().expect("an event loop");
        let (state, _input) = NescopeState::new(
            display.handle(),
            event_loop.handle(),
            640,
            480,
            60,
            false,
            None,
            CatalogPublisher::disabled(),
        );
        (display, state)
    }

    fn layer_key(id: u32) -> LayerSurfaceKey {
        LayerSurfaceKey {
            kind: LayerSurfaceKind::X11,
            id,
        }
    }

    /// A picture the layer's encoder announced in these tests.
    fn layer_format(width: u32, height: u32, fps: u16) -> LayerFormat {
        LayerFormat {
            codec_id: nesprotocol::v4::codec::CODEC_ID_H264,
            width,
            height,
            fps,
            bit_depth: 8,
            chroma: 0,
        }
    }

    /// `Added` names a surface; only `Format` says what its encoder produces.
    /// A window whose surface has no picture yet must not advertise `LAYER`:
    /// the hub would have nothing to register and no codec for the bytes.
    #[test]
    fn a_layer_without_a_format_is_not_advertised() {
        let (_display, mut state) = headless();
        let identity = WindowIdentity::X11(0x30);

        state.catalog.open(&identity, WindowMeta::default(), false);
        state.layer_map.note(4242, layer_key(0x30));
        assert!(
            state
                .layer_map
                .resolve(4242, layer_key(0x30), &identity)
                .is_some(),
            "the surface names the window"
        );

        state.publish_layer_sources(&identity);
        assert_eq!(
            state.catalog.sources(&identity),
            Some(CaptureSources::NONE),
            "a surface with no announced picture is not a layer source"
        );
        assert_eq!(
            state.layer_map.layer_binding(&identity),
            None,
            "there is no picture to carry on a LayerStream"
        );

        // The encoder's announcement is what makes it a source.
        let format = layer_format(1920, 1080, 60);
        assert!(
            state.layer_map.set_format(4242, layer_key(0x30), format),
            "the first format for a known surface is a change"
        );
        state.publish_layer_sources(&identity);
        assert_eq!(
            state.catalog.sources(&identity),
            Some(CaptureSources::LAYER),
            "the window now has a layer producer with a picture"
        );
        assert_eq!(
            state.layer_map.layer_binding(&identity),
            Some((4242, format)),
            "the binding carries the process and the picture"
        );
    }

    /// A layer that re-inits its encoder announces a new picture. The stored
    /// binding is updated, not left describing the old stream, and a surface
    /// that goes away takes its picture with it.
    #[test]
    fn a_late_format_updates_the_binding() {
        let (_display, mut state) = headless();
        let identity = WindowIdentity::X11(0x31);

        state.catalog.open(&identity, WindowMeta::default(), false);
        state.layer_map.note(4242, layer_key(0x31));
        state
            .layer_map
            .resolve(4242, layer_key(0x31), &identity)
            .expect("the surface names the window");
        state.publish_layer_sources(&identity);

        let first = layer_format(1280, 720, 30);
        state.note_layer_surface(4242, LayerMessage::Format(layer_key(0x31), first));
        assert_eq!(
            state.layer_map.layer_binding(&identity),
            Some((4242, first))
        );
        assert_eq!(
            state.catalog.sources(&identity),
            Some(CaptureSources::LAYER),
            "the format is what advertises the layer source"
        );

        // The encoder re-initialises at another size: the record and the
        // binding both move, and an identical re-announcement is not a change.
        let second = layer_format(1920, 1080, 60);
        state.note_layer_surface(4242, LayerMessage::Format(layer_key(0x31), second));
        assert!(
            !state.layer_map.set_format(4242, layer_key(0x31), second),
            "the same picture announced again changes nothing"
        );
        assert_eq!(
            state.layer_map.layer_binding(&identity),
            Some((4242, second)),
            "a re-init replaces the picture the binding carries"
        );
        assert_eq!(
            state.catalog.sources(&identity),
            Some(CaptureSources::LAYER),
            "the window is still a layer source across the re-init"
        );

        // Removed drops both the mapping and its picture.
        assert_eq!(
            state.layer_map.forget(4242, layer_key(0x31)),
            Some(identity.clone())
        );
        state.publish_layer_retraction(&identity);
        assert_eq!(state.layer_map.layer_binding(&identity), None);
        assert_eq!(
            state.catalog.sources(&identity),
            Some(CaptureSources::NONE),
            "the record loses the layer with its picture"
        );
    }

    /// The catalogued-but-unmapped case, which is where a retraction used to
    /// leave `LAYER` in the record: there is no window in `space` to probe, and
    /// a layer surface destroyed while a window is hidden (or after its
    /// toplevel is gone but before the entry closes) must still move the
    /// record before `LayerGone` is sent.
    #[test]
    fn a_hidden_unmapped_window_still_publishes_the_layer_removal() {
        let (_display, mut state) = headless();
        let identity = WindowIdentity::X11(0x2a);

        state.catalog.open(&identity, WindowMeta::default(), false);
        state.catalog.set_sources(
            &identity,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        assert_eq!(
            state.layer_map.note(4242, layer_key(0x2a)),
            None,
            "the announcement arrives before anything names it"
        );
        assert!(
            state
                .layer_map
                .resolve(4242, layer_key(0x2a), &identity)
                .is_some()
        );

        // The surface is destroyed while the window is not in the space: an X11
        // unmap, or a toplevel whose entry is still open.
        assert_eq!(
            state.layer_map.forget(4242, layer_key(0x2a)),
            Some(identity.clone())
        );
        assert!(
            state.window_by_identity(&identity).is_none(),
            "the bug was reachable only when the window was absent"
        );
        state.publish_layer_retraction(&identity);

        assert_eq!(
            state.catalog.sources(&identity),
            Some(CaptureSources::NONE),
            "the record must lose LAYER even with no window to probe"
        );
    }

    /// An unmapped LAYER-only window is absent from `space`, but the hub can
    /// still ask for its buffer. The refresh must resolve the id through the
    /// catalog rather than the space, or the binding is never re-sent.
    #[test]
    fn a_hidden_unmapped_window_can_reannounce_its_layer_binding() {
        let (_display, mut state) = headless();
        let identity = WindowIdentity::X11(0x2c);

        state.catalog.open(&identity, WindowMeta::default(), false);
        assert!(
            state.window_by_identity(&identity).is_none(),
            "the window is catalogued but not mapped, as after an X11 unmap"
        );
        state.layer_map.note(4242, layer_key(0x2c));
        assert!(
            state
                .layer_map
                .resolve(4242, layer_key(0x2c), &identity)
                .is_some()
        );
        state
            .layer_map
            .set_format(4242, layer_key(0x2c), layer_format(1920, 1080, 60));

        let id = state
            .catalog
            .window_id(&identity)
            .expect("the catalog holds the window");
        state.rebind_layer_stream(id);

        assert!(
            state.layer_binding.contains(&identity),
            "the binding was re-announced from the catalog identity, with no window in space"
        );
    }

    /// The out-of-space branch of `publish_layer_sources` is where an unmapped
    /// window gains `LAYER`; it must send the binding too, not only write the
    /// record.
    #[test]
    fn a_hidden_unmapped_window_announces_the_layer_when_it_turns_on() {
        let (_display, mut state) = headless();
        let identity = WindowIdentity::X11(0x2d);

        state.catalog.open(&identity, WindowMeta::default(), false);
        state.layer_map.note(4242, layer_key(0x2d));
        assert!(
            state
                .layer_map
                .resolve(4242, layer_key(0x2d), &identity)
                .is_some()
        );
        state
            .layer_map
            .set_format(4242, layer_key(0x2d), layer_format(1920, 1080, 60));

        state.publish_layer_sources(&identity);

        assert_eq!(
            state.catalog.sources(&identity),
            Some(CaptureSources::LAYER),
            "the unmapped window advertises its layer source"
        );
        assert!(
            state.layer_binding.contains(&identity),
            "the LAYER bit turning on out of space also announced the pid binding"
        );
    }

    /// An export refusal withdraws the request; it does not erase a layer
    /// source that can still carry the window.
    #[test]
    fn an_export_failure_keeps_the_layer_bit() {
        let (_display, mut state) = headless();
        let identity = WindowIdentity::X11(0x2b);

        state.catalog.open(&identity, WindowMeta::default(), false);
        state.catalog.set_sources(
            &identity,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        state.layer_map.note(4242, layer_key(0x2b));
        assert!(
            state
                .layer_map
                .resolve(4242, layer_key(0x2b), &identity)
                .is_some()
        );
        state
            .layer_map
            .set_format(4242, layer_key(0x2b), layer_format(1920, 1080, 60));

        state.publish_export_refusal(&identity, false);
        assert_eq!(
            state.catalog.sources(&identity),
            Some(CaptureSources::LAYER),
            "the layer is the source the failed export does not touch"
        );

        // And the same rule with an overlay: nothing can carry the window.
        state.publish_export_refusal(&identity, true);
        assert_eq!(
            state.catalog.sources(&identity),
            Some(CaptureSources::NONE),
            "an overlay suppresses the layer even after an export failure"
        );
    }

    /// A probe that fails is a question that could not be asked. A commit must
    /// keep the source and the hub's request, and export nothing: attempting the
    /// export would fail on the same ioctl and the refusal would withdraw the
    /// request and publish `NONE`, turning a transient error into a lost stream.
    #[test]
    fn a_failed_probe_does_not_export_or_drop_the_source() {
        let (_display, mut state) = headless();
        // A real buffer, so the export path would run if the guard did not stop
        // it — and would refuse it.
        let (_buffer_display, buffer) = renderer_buffer();
        let identity = WindowIdentity::X11(0x2e);

        let id = state
            .catalog
            .open(&identity, WindowMeta::default(), false)
            .expect("catalogued");
        state
            .catalog
            .set_sources(&identity, CaptureSources::COMPOSITOR);
        state.record_buffer_request(id);

        state
            .window_export
            .fail_probe_once(std::io::ErrorKind::Other);
        state.publish_commit(&identity, Some(&buffer), false, false);

        assert_eq!(
            state.catalog.sources(&identity),
            Some(CaptureSources::COMPOSITOR),
            "a source the probe could not re-confirm is kept, not retracted"
        );
        assert!(
            state.window_export.is_requested(id),
            "the hub's request survives a transient probe failure"
        );
        assert_eq!(
            state.window_export.held_seq(id),
            None,
            "no frame was exported, so nothing is held"
        );

        // The next commit asks again and answers for real: the injected
        // failure is one shot, and the record is unchanged by the retry.
        state.publish_commit(&identity, Some(&buffer), false, false);
        assert_eq!(
            state.catalog.sources(&identity),
            Some(CaptureSources::NONE),
            "the same buffer really is not exportable, and the second commit says so"
        );
    }

    /// A window whose layer bit was suppressed by an overlay never got a
    /// `LayerStream`; retracting its surface must not announce the end of a
    /// binding the hub never had.
    #[test]
    fn a_retraction_without_a_binding_sends_no_layer_gone() {
        let (_display, mut state) = headless();
        let identity = WindowIdentity::X11(0x2f);

        state.catalog.open(&identity, WindowMeta::default(), false);
        state.catalog.set_sources(
            &identity,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        state.layer_map.note(4242, layer_key(0x2f));
        assert!(
            state
                .layer_map
                .resolve(4242, layer_key(0x2f), &identity)
                .is_some()
        );

        // No `LayerStream` was ever sent for this window (an overlay kept the
        // bit off), so there is no binding to retract.
        assert!(
            !state.take_layer_binding(&identity),
            "a retraction must not announce a binding that was never sent"
        );
        state.layer_map.forget(4242, layer_key(0x2f));
        state.publish_layer_retraction(&identity);
        assert_eq!(
            state.catalog.sources(&identity),
            Some(CaptureSources::NONE),
            "the record still loses the layer bit"
        );

        // A binding that was announced is retracted exactly once.
        state.layer_binding.insert(identity.clone());
        assert!(
            state.take_layer_binding(&identity),
            "an announced binding is what LayerGone retracts"
        );
        assert!(
            !state.take_layer_binding(&identity),
            "and it is retracted only once"
        );
    }

    /// The feedback is a promise: only a modifier the hub can import may be
    /// offered. `DRM_FORMAT_MOD_INVALID` is refused by the import path, so a
    /// client that selected it would produce a window the catalog has to retract.
    #[test]
    fn the_dmabuf_feedback_offers_only_linear_modifiers() {
        let formats = dmabuf_formats();

        assert!(!formats.is_empty(), "a client needs at least one format");
        assert!(
            formats
                .iter()
                .all(|format| format.modifier == Modifier::Linear),
            "every offered modifier must be importable: {formats:?}"
        );
        assert!(
            !formats
                .iter()
                .any(|format| format.modifier == Modifier::Invalid),
            "an invalid modifier is refused by the hub and must not be advertised"
        );

        // Each picture needs both spellings; dropping the opaque one makes Mesa
        // skip the VkFormat without telling either side.
        for (alpha, opaque) in [
            (Fourcc::Argb8888, Fourcc::Xrgb8888),
            (Fourcc::Abgr8888, Fourcc::Xbgr8888),
            (Fourcc::Abgr2101010, Fourcc::Xbgr2101010),
            (Fourcc::Argb2101010, Fourcc::Xrgb2101010),
            (Fourcc::Abgr16161616f, Fourcc::Xbgr16161616f),
        ] {
            assert!(
                formats.iter().any(|format| format.code == alpha),
                "{alpha:?} is missing"
            );
            assert!(
                formats.iter().any(|format| format.code == opaque),
                "{opaque:?} is missing"
            );
        }
    }
}
