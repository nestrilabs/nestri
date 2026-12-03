//! Publishing the window catalog to neshub over the compositor window IPC.
//!
//! [`crate::catalog`] is pure state; this module is the adapter that turns a
//! Smithay [`Window`] into [`WindowMeta`] and the [`CatalogChange`]s into
//! [`WindowIpc`] datagrams. It is the only place in nescope that knows both
//! worlds.
//!
//! # Direction and lifetime
//!
//! nescope dials out to the hub (`neshub` listens), exactly as it does for the
//! input IPC. A hub that is not there at startup is not an error: the client is
//! disabled, one warning is logged, and the compositor runs unchanged. A send
//! that fails later is logged and the client is dropped; the catalog keeps its
//! state, so nothing the compositor does depends on the hub still listening.
//! Sends happen on the event-loop thread, from the same calls that map, commit
//! and unmap a window, so a catalog change and the Wayland event that caused it
//! are never reordered.
//!
//! The same connection carries the hub's answers back: `BufferRequest`,
//! `BufferCancel` and `BufferAck`. [`WindowIpcClient::reader`] hands the
//! socket's read half to a calloop source ([`service_window_ipc`]), so those
//! messages are read with the compositor instead of on a thread, and the socket
//! is non-blocking so a request cannot delay a frame. A hub that hangs up drops
//! the source and the send path; the catalog and the compositor are untouched.
//!
//! # Identity
//!
//! A [`WindowKey`] is process-local and never leaves nescope. This module mints
//! one per [`WindowIdentity`] from a monotonic counter, hands it to the catalog,
//! and drops the mapping when the window closes. The [`WindowId`] the catalog
//! allocates is the only identity on the wire, and it is never reused.
//!
//! # Metadata
//!
//! `has_overlays` means "has a mapped subsurface or a mapped xdg popup".
//! Popups are tracked by a [`smithay::desktop::PopupManager`], so a menu that a
//! client actually maps is visible here; a popup the client creates and never
//! commits is not. Their consequence differs from a subsurface's: a mapped
//! subsurface means the window's *own buffer* cannot be a compositor source,
//! while a popup only takes the window off the layer path (`LAYER`), because
//! the layer reads the main swapchain. X11 override-redirect windows are
//! separate, uncatalogued windows, not overlays of a catalogue entry. X11
//! fullscreen is likewise not tracked in 2B1 and is recorded as `false`; only
//! an xdg toplevel's committed fullscreen state is reported.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::sync::Arc;

use calloop::PostAction;
use nesprotocol::v4::control::{CaptureSources, WindowRole};
use nesprotocol::v4::ids::WindowId;
use nesprotocol::v4::layer_ipc::LayerFormat;
use nesprotocol::v4::window_ipc::{
    BufferFrame, MAX_WINDOW_IPC, WindowIpc, recv_window_ipc, send_window_ipc,
};
use smithay::desktop::Window;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::wayland::compositor::{
    BufferAssignment, SurfaceAttributes, get_children, with_states,
};
use smithay::wayland::shell::xdg::XdgToplevelSurfaceData;

use crate::catalog::{CatalogChange, WindowCatalogState, WindowKey, WindowMeta};
use crate::state::NescopeState;

/// The compositor actions a hub message performs.
///
/// Extracted so the socket reader's dispatch is testable without a live
/// `NescopeState` (which needs a Wayland display and a mapped window). The
/// production implementation is the only one that touches a `Window`; the test
/// records which calls a datagram produced.
pub(crate) trait HubWindowTarget {
    /// The hub asked for this window's buffers.
    fn request_buffer(&mut self, window: WindowId);
    /// Offer the buffer the window already shows, so an idle window is not
    /// left waiting for another commit before it can stream.
    fn offer_committed_buffer(&mut self, window: WindowId);
    /// The hub no longer wants this window's buffers.
    fn cancel_buffer(&mut self, window: WindowId);
    /// The hub finished with one exported frame. Returns whether it named a
    /// frame this compositor was holding.
    fn acknowledge_buffer(&mut self, window: WindowId, seq: u32) -> bool;
    /// The connection is gone: no request or hold may outlive it.
    fn disconnect(&mut self);
}

impl HubWindowTarget for NescopeState {
    fn request_buffer(&mut self, window: WindowId) {
        self.record_buffer_request(window);
        // `BufferRequest` is the only per-window message the hub has, so it is
        // also the re-subscribe: a hub that lost the `LayerStream` datagram (a
        // full socket, a connection that came back) gets the pid binding again
        // the next time it asks for the window. The request itself exports
        // nothing for a layer-only window — there is no compositor buffer.
        self.rebind_layer_stream(window);
    }

    fn offer_committed_buffer(&mut self, window: WindowId) {
        self.publish_existing_buffer(window);
    }

    fn cancel_buffer(&mut self, window: WindowId) {
        self.window_export.cancel(window);
    }

    fn acknowledge_buffer(&mut self, window: WindowId, seq: u32) -> bool {
        self.window_export.ack(window, seq)
    }

    fn disconnect(&mut self) {
        self.window_export.cancel_all();
        self.catalog.disconnect();
    }
}

// ── The socket ─────────────────────────────────────────────────

/// A connected `SOCK_SEQPACKET` socket to the hub's window IPC.
///
/// The socket is non-blocking and shared: the publisher sends on it and the
/// calloop reader source receives on it, and both hold the same descriptor.
/// A send that cannot complete is treated as a failed send — the client is
/// dropped, the catalog is not.
#[derive(Debug, Clone)]
pub struct WindowIpcClient {
    socket: Arc<UnixDatagram>,
}

impl WindowIpcClient {
    /// Dial the hub's window IPC socket.
    pub fn connect(path: &Path) -> io::Result<Self> {
        // `SOCK_SEQPACKET`, not `SOCK_DGRAM`: std's `UnixDatagram` is a DGRAM
        // socket, which does not deliver a message's `SCM_RIGHTS` descriptors
        // with that message. Non-blocking so a hub that stops reading drops the
        // client instead of stalling the event loop.
        let fd = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                0,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a fresh descriptor owned by this process and nothing
        // else holds it; `UnixDatagram` closes it on drop.
        let socket = unsafe { UnixDatagram::from_raw_fd(fd) };

        let (address, length) = socket_address(path)?;
        // SAFETY: `address` is a `sockaddr_un` initialised for `length` bytes
        // and the socket is a live AF_UNIX descriptor.
        let connected = unsafe {
            libc::connect(
                socket.as_raw_fd(),
                &address as *const libc::sockaddr_un as *const libc::sockaddr,
                length,
            )
        };
        if connected != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            socket: Arc::new(socket),
        })
    }

    /// Send one message. Catalog messages carry no descriptors; a buffer frame
    /// carries its planes and its fence.
    pub fn send(&self, message: &WindowIpc, fds: &[RawFd]) -> io::Result<()> {
        send_window_ipc(&self.socket, message, fds)
    }

    /// A handle on the same socket, for the event loop to read the hub's
    /// requests from while the publisher keeps sending on it.
    ///
    /// One socket, two directions: the hub sends `BufferRequest`,
    /// `BufferCancel` and `BufferAck` back down the connection nescope dialled.
    pub fn reader(&self) -> Arc<UnixDatagram> {
        self.socket.clone()
    }
}

/// Anything the publisher can send a catalog message or a buffer frame to.
///
/// A trait rather than a concrete socket so the adapter's bookkeeping can be
/// tested without a hub: the tests hand it a recorder. `fds` is empty for every
/// catalog message and is the planes-then-fence list for a buffer frame.
pub trait CatalogSink {
    /// Send one message. An error means the sink is gone.
    fn send_message(&mut self, message: &WindowIpc, fds: &[RawFd]) -> io::Result<()>;
}

impl CatalogSink for WindowIpcClient {
    fn send_message(&mut self, message: &WindowIpc, fds: &[RawFd]) -> io::Result<()> {
        self.send(message, fds)
    }
}

// ── Window identity ────────────────────────────────────────────

/// What names a window inside nescope before the catalog gives it an id.
///
/// A Wayland toplevel is its root `wl_surface`; an X11 window is the X11
/// window id. Both survive re-mapping and metadata changes, which is what makes
/// the key stable for the window's whole time in the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WindowIdentity {
    /// An xdg toplevel, named by the root surface's object id.
    Wayland(ObjectId),
    /// An X11 window, named by its X11 window id.
    X11(u32),
}

impl WindowIdentity {
    /// The identity of a Wayland toplevel surface.
    pub fn wayland(surface: &WlSurface) -> Self {
        Self::Wayland(surface.id())
    }

    /// The identity of an X11 window.
    pub fn x11(window: u32) -> Self {
        Self::X11(window)
    }
}

/// The identity of a mapped [`Window`], if it has one this build can name.
///
/// A window always has either a toplevel or an X11 surface; `None` would be a
/// Smithay surface kind this build does not create.
pub fn identity_of(window: &Window) -> Option<WindowIdentity> {
    if let Some(toplevel) = window.toplevel() {
        Some(WindowIdentity::wayland(toplevel.wl_surface()))
    } else {
        window
            .x11_surface()
            .map(|x11| WindowIdentity::x11(x11.window_id()))
    }
}

// ── Metadata ───────────────────────────────────────────────────

/// One surface in a window's subsurface tree.
///
/// Kept as a tree so the "is it an overlay?" rule is testable without a Wayland
/// socket: only `window_facts` builds it from Smithay, and a test can describe
/// a mapped subsurface or an unmapped child directly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SurfaceNode {
    /// Whether this surface has committed a buffer. A subsurface with no
    /// committed buffer is not presented, so it is not an overlay.
    pub mapped: bool,
    /// Subsurfaces below this one.
    pub children: Vec<SurfaceNode>,
}

impl SurfaceNode {
    /// How many mapped surfaces this node and its descendants contain.
    fn mapped_count(&self) -> usize {
        usize::from(self.mapped)
            + self
                .children
                .iter()
                .map(SurfaceNode::mapped_count)
                .sum::<usize>()
    }
}

/// The Smithay-described inputs [`meta_from_window`] maps to [`WindowMeta`].
///
/// Split from the [`Window`] so the mapping is testable without a live Wayland
/// socket: the tests build these by hand, and only `window_facts` touches
/// Smithay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowFacts {
    /// The title the client set, when it has set one.
    pub title: Option<String>,
    /// The application id, when the window supplies one.
    pub app_id: Option<String>,
    /// The window's role.
    pub role: nesprotocol::v4::control::WindowRole,
    /// Whether the window is fullscreen in its committed state.
    pub fullscreen: bool,
    /// The window's subsurface tree, whether mapped or not.
    pub subsurfaces: Vec<SurfaceNode>,
    /// The xdg popups below the window's root surface, whether mapped or not.
    ///
    /// A popup is a second surface tree, like a subsurface, but it is tracked
    /// separately because the two have different consequences: a mapped
    /// subsurface means the window's own buffer is incomplete (so it is not a
    /// compositor source either), while a popup only takes the window off the
    /// layer path — the compositor still exports the window's buffer.
    pub popups: Vec<SurfaceNode>,
    /// The window's committed logical size, absent before its first buffer.
    pub size: Option<(u32, u32)>,
}

impl Default for WindowFacts {
    fn default() -> Self {
        Self {
            title: None,
            app_id: None,
            role: nesprotocol::v4::control::WindowRole::Regular,
            fullscreen: false,
            subsurfaces: Vec::new(),
            popups: Vec::new(),
            size: None,
        }
    }
}

/// The window's metadata for the catalog.
///
/// `output` is the fallback logical size, used before the window has committed
/// its first buffer. `primary` is the focus signal the catalog records as
/// `focused`; whether the window is the primary hint is decided by the catalog,
/// not here.
pub fn meta_from_window(window: &Window, output: (u32, u32), primary: bool) -> WindowMeta {
    meta_from_facts(&window_facts(window), output, primary)
}

/// Map gathered facts to catalog metadata.
pub(crate) fn meta_from_facts(
    facts: &WindowFacts,
    output: (u32, u32),
    focused: bool,
) -> WindowMeta {
    // The committed logical size is what the client is showing; the output is
    // only the size a window is configured to before its first buffer arrives.
    let (width, height) = facts.size.unwrap_or(output);
    WindowMeta {
        // An absent title is an empty one on the wire: the record exists as
        // soon as the window does, and a client must not have to treat "not
        // set yet" and "set to nothing" differently.
        title: facts.title.clone().unwrap_or_default(),
        app_id: facts.app_id.clone(),
        role: facts.role,
        width,
        height,
        focused,
        fullscreen: facts.fullscreen,
        // A mapped subsurface or popup is a second surface tree the window's
        // committed buffer cannot contain. An unmapped child is not presented,
        // so it is not an overlay.
        has_overlays: facts
            .subsurfaces
            .iter()
            .map(SurfaceNode::mapped_count)
            .sum::<usize>()
            > 0
            || facts
                .popups
                .iter()
                .map(SurfaceNode::mapped_count)
                .sum::<usize>()
                > 0,
    }
}

/// Read the facts [`meta_from_facts`] needs from a mapped window.
fn window_facts(window: &Window) -> WindowFacts {
    let size = committed_size(window);

    if let Some(toplevel) = window.toplevel() {
        let surface = toplevel.wl_surface();
        let (title, app_id) = xdg_title_and_app_id(surface);
        // A toplevel with a parent is a dialog owned by that window; a plain
        // xdg toplevel is a regular window.
        let role = if toplevel.parent().is_some() {
            WindowRole::Dialog
        } else {
            WindowRole::Regular
        };
        WindowFacts {
            title,
            app_id,
            role,
            fullscreen: toplevel
                .current_state()
                .states
                .contains(xdg_toplevel::State::Fullscreen),
            subsurfaces: window_subsurfaces(window),
            popups: window_popups(window),
            size,
        }
    } else if let Some(x11) = window.x11_surface() {
        let class = x11.class();
        WindowFacts {
            title: Some(x11.title()),
            // X11 has no app id; the WM_CLASS class is the nearest stable
            // application name and is what the rest of nescope already groups
            // windows by.
            app_id: (!class.is_empty()).then_some(class),
            role: x11_role(x11),
            // X11 fullscreen is not tracked in 2B1. The compositor sets
            // fullscreen only on an xdg toplevel, and reporting an X11 WM
            // property here would claim a state nothing else in nescope
            // agrees with.
            fullscreen: false,
            subsurfaces: window_subsurfaces(window),
            popups: window_popups(window),
            size,
        }
    } else {
        // A window with neither surface kind is a Smithay shape this build
        // does not create. The catalog still gets an honest empty record.
        WindowFacts {
            size,
            ..WindowFacts::default()
        }
    }
}

/// The window's committed logical size, if it has committed a buffer.
///
/// `Window::geometry()` is the surface geometry clamped to the bounding box;
/// before the first buffer both are empty, and the output size is the honest
/// fallback rather than reporting a 0×0 window.
fn committed_size(window: &Window) -> Option<(u32, u32)> {
    let size = window.geometry().size;
    (size.w > 0 && size.h > 0).then_some((size.w as u32, size.h as u32))
}

/// The window's root surface: the toplevel's, or the one XWayland gave it.
fn window_root_surface(window: &Window) -> Option<WlSurface> {
    window
        .toplevel()
        .map(|toplevel| toplevel.wl_surface().clone())
        .or_else(|| window.x11_surface().and_then(|x11| x11.wl_surface()))
}

/// The subsurface trees below a window's root surface, mapped or not.
///
/// An X11 window's tree hangs off the wl_surface XWayland gave it, so both
/// surface kinds are read the same way.
fn window_subsurfaces(window: &Window) -> Vec<SurfaceNode> {
    window_root_surface(window)
        .map(|surface| subsurface_tree(&surface))
        .unwrap_or_default()
}

/// The xdg popups below a window's root surface, mapped or not.
///
/// Popups are tracked by Smithay's [`PopupManager`], which stores the tree on
/// the parent surface: a popup that was never tracked is not here, and that is
/// the honest answer — an untracked popup never commits a buffer either.
fn window_popups(window: &Window) -> Vec<SurfaceNode> {
    let Some(root) = window_root_surface(window) else {
        return Vec::new();
    };
    smithay::desktop::PopupManager::popups_for_surface(&root)
        .map(|(popup, _)| SurfaceNode {
            mapped: surface_has_buffer(popup.wl_surface()),
            children: Vec::new(),
        })
        .collect()
}

/// Whether a window presents more than its own committed buffer.
///
/// This is the same `has_overlays` the catalog reports, asked directly of a
/// [`Window`]: the buffer-export path needs the answer without building a whole
/// metadata record for it. It counts popups as well as subsurfaces, because a
/// consumer that selects a capture source must not choose the layer for a
/// window whose main swapchain cannot contain everything on screen.
pub fn window_has_overlays(window: &Window) -> bool {
    window_has_subsurface_overlays(window)
        || window_popups(window)
            .iter()
            .map(SurfaceNode::mapped_count)
            .sum::<usize>()
            > 0
}

/// Whether a mapped subsurface makes the window's own buffer incomplete.
///
/// This is narrower than [`window_has_overlays`] on purpose. A subsurface is
/// painted into the window and its buffer genuinely cannot contain it, so the
/// compositor source is refused. A popup is a separate top-level tree the
/// compositor draws above the window: the window's buffer still describes the
/// window, so the compositor source stays — only the layer path is refused,
/// because the layer captures the swapchain alone.
pub fn window_has_subsurface_overlays(window: &Window) -> bool {
    window_subsurfaces(window)
        .iter()
        .map(SurfaceNode::mapped_count)
        .sum::<usize>()
        > 0
}

/// The subsurface tree below a surface.
///
/// `mapped` is a committed buffer: a subsurface that has not committed one is
/// not presented, so it is not an overlay yet. Nested subsurfaces count too —
/// the window's buffer cannot contain any of them.
fn subsurface_tree(surface: &WlSurface) -> Vec<SurfaceNode> {
    get_children(surface)
        .into_iter()
        .map(|child| SurfaceNode {
            mapped: surface_has_buffer(&child),
            children: subsurface_tree(&child),
        })
        .collect()
}

/// Whether a surface has a committed buffer in its current state.
fn surface_has_buffer(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        let mut attributes = states.cached_state.get::<SurfaceAttributes>();
        matches!(
            attributes.current().buffer,
            Some(BufferAssignment::NewBuffer(_))
        )
    })
}

/// The title and app id an xdg toplevel has committed.
fn xdg_title_and_app_id(surface: &WlSurface) -> (Option<String>, Option<String>) {
    with_states(surface, |states| {
        states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .and_then(|data| data.lock().ok())
            .map(|attributes| (attributes.title.clone(), attributes.app_id.clone()))
            .unwrap_or((None, None))
    })
}

/// The role an X11 window's properties describe.
fn x11_role(window: &smithay::xwayland::X11Surface) -> WindowRole {
    if window.is_popup() {
        WindowRole::Popup
    } else if window.is_transient_for().is_some() {
        WindowRole::Dialog
    } else {
        WindowRole::Regular
    }
}

/// The `sockaddr_un` for `path`, and the length `connect` must be given.
///
/// A unix socket path is bytes, not UTF-8: `sun_path` is copied verbatim from
/// the `OsStr` so a non-UTF-8 path still works, and a path that does not fit is
/// refused rather than truncated into a different socket's name.
fn socket_address(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let bytes = path.as_os_str().as_bytes();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if bytes.is_empty() || bytes.len() >= address.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "window IPC path {path:?} is not a unix socket path (1..{} bytes)",
                address.sun_path.len() - 1
            ),
        ));
    }
    for (slot, byte) in address.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    let offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
    let length = (offset + bytes.len() + 1) as libc::socklen_t;
    Ok((address, length))
}

// ── Publisher ──────────────────────────────────────────────────

/// The catalog plus the one connection that publishes it.
///
/// Every mutating method sends the [`CatalogChange`]s the catalog produced and
/// nothing else. With no sink the catalog still tracks windows: a hub that
/// connects later (2B1 has no reconnect, but a later task does) must not need
/// the compositor to replay its history from the windows themselves.
#[derive(Debug)]
pub struct CatalogPublisher<S: CatalogSink = WindowIpcClient> {
    sink: Option<S>,
    catalog: WindowCatalogState,
    next_key: WindowKey,
    keys: HashMap<WindowIdentity, WindowKey>,
}

impl<S: CatalogSink> CatalogPublisher<S> {
    /// A publisher that sends to `sink`, or tracks the catalog without one.
    pub fn with_sink(sink: Option<S>) -> Self {
        Self {
            sink,
            catalog: WindowCatalogState::new(),
            next_key: 0,
            keys: HashMap::new(),
        }
    }

    /// Catalogue a window on its first map.
    ///
    /// A window already catalogued keeps its id: mapping the same window again
    /// is not a second window. An X11 client unmaps and remaps on fullscreen
    /// and minimise transitions, so a remap refreshes the record in place and
    /// sends `Changed` only if a field actually differs. Returns the id the
    /// catalog gave the window.
    pub fn open(
        &mut self,
        identity: &WindowIdentity,
        meta: WindowMeta,
        primary: bool,
    ) -> Option<WindowId> {
        if let Some(key) = self.keys.get(identity).copied() {
            // The id survives the remap; only the metadata can have moved
            // while the window was hidden.
            let changes = self.catalog.changed(key, meta, primary);
            self.dispatch(changes);
            return self.catalog.window(key);
        }

        let key = self.next_key;
        // Keys are process-local and monotonic; wrapping would alias two live
        // windows, so the same hard stop the catalog uses applies here.
        self.next_key = key
            .checked_add(1)
            .expect("window key space exhausted: keys cannot be reused");
        self.keys.insert(identity.clone(), key);

        let changes = self.catalog.opened(key, meta, primary);
        let id = self.catalog.window(key);
        self.dispatch(changes);
        id
    }

    /// Re-read a catalogued window's metadata.
    ///
    /// The catalog emits `Changed` only if a field differs, so calling this on
    /// every commit is cheap and never repeats a record.
    pub fn refresh(&mut self, identity: &WindowIdentity, meta: WindowMeta, primary: bool) {
        let Some(&key) = self.keys.get(identity) else {
            // A window that is not catalogued has nothing to update; a commit
            // that wins the race against a close must not resurrect it.
            return;
        };
        let changes = self.catalog.changed(key, meta, primary);
        self.dispatch(changes);
    }

    /// Remove a window from the catalog and release its key.
    ///
    /// Returns whether the window was catalogued. A second close is a no-op:
    /// the toplevel or X11 window may report its end twice.
    pub fn close(&mut self, identity: &WindowIdentity) -> bool {
        let Some(key) = self.keys.remove(identity) else {
            return false;
        };
        let changes = self.catalog.closed(key);
        self.dispatch(changes);
        true
    }

    /// Move the primary hint, or clear it with `None`.
    pub fn set_primary(&mut self, identity: Option<&WindowIdentity>) {
        let key = match identity {
            None => None,
            Some(identity) => match self.keys.get(identity) {
                Some(&key) => Some(key),
                // A window that is not catalogued cannot be primary. Saying so
                // is a no-op, not a clear: the caller's intent was this window.
                None => return,
            },
        };
        let changes = self.catalog.set_primary(key);
        self.dispatch(changes);
    }

    /// Report which capture sources a catalogued window offers.
    ///
    /// `sources` is metadata: the catalog emits `Changed` only when it actually
    /// differs, so reporting the same set on every commit is free. A window
    /// that is not catalogued has no sources to report and is ignored.
    pub fn set_sources(&mut self, identity: &WindowIdentity, sources: CaptureSources) {
        let Some(&key) = self.keys.get(identity) else {
            return;
        };
        let Some(id) = self.catalog.window(key) else {
            return;
        };
        let changes = self.catalog.set_sources(id, sources);
        self.dispatch(changes);
    }

    /// Tell the hub which process a window's layer frames arrive from.
    ///
    /// Sent once when the window gains its first layer surface. The catalog's
    /// `Changed` says the window now advertises `LAYER`; this says whose layer
    /// datagrams carry it, which the catalog record does not carry and must not:
    /// a pid is capture transport, not window metadata.
    pub fn announce_layer(&mut self, identity: &WindowIdentity, pid: u32, format: LayerFormat) {
        let Some(window) = self.window_id(identity) else {
            return;
        };
        self.send_one(WindowIpc::LayerStream {
            window,
            pid,
            format,
        });
    }

    /// Tell the hub the window no longer has a layer surface.
    ///
    /// Sent when the last key goes away but the window stays catalogued. A
    /// close needs none: `Closed` already retires the id, and a `LayerGone` for
    /// it would name a window the hub has been told is gone.
    pub fn announce_layer_gone(&mut self, identity: &WindowIdentity) {
        let Some(window) = self.window_id(identity) else {
            return;
        };
        self.send_one(WindowIpc::LayerGone { window });
    }

    /// The sources a catalogued window currently reports.
    pub fn sources(&self, identity: &WindowIdentity) -> Option<CaptureSources> {
        let key = self.keys.get(identity).copied()?;
        let id = self.catalog.window(key)?;
        self.catalog
            .entries()
            .find(|info| info.id == id)
            .map(|info| info.sources)
    }

    /// Send one buffer frame with its plane and fence descriptors.
    ///
    /// Returns whether it was sent. The caller must not hold the buffer for a
    /// frame the hub never received.
    ///
    /// A full socket is not a dead hub: `EAGAIN`/`EWOULDBLOCK` drops this one
    /// frame and keeps the connection, because the next commit will offer
    /// another. Only the errors a closed peer produces drop the sink.
    pub fn send_frame(&mut self, frame: BufferFrame, fds: &[RawFd]) -> bool {
        let Some(sink) = self.sink.as_mut() else {
            return false;
        };
        match sink.send_message(&WindowIpc::BufferFrame(frame), fds) {
            Ok(()) => true,
            Err(error) if hub_is_gone(&error) => {
                tracing::warn!(
                    %error,
                    "window IPC frame send failed — catalog publishing disabled for this session"
                );
                self.sink = None;
                false
            }
            Err(error) => {
                // Backpressure, not an incident: the hub is behind, not gone.
                tracing::debug!(%error, "window IPC frame not sent; the hub stays connected");
                false
            }
        }
    }

    /// Drop the connection without touching the catalog.
    ///
    /// Called when the socket reports the hub has gone: the compositor keeps
    /// its windows and its ids, and nothing tries to send on a dead socket.
    pub fn disconnect(&mut self) {
        self.sink = None;
    }

    /// The wire id a catalogued window was given.
    ///
    /// Read by the buffer-export path: the export state is keyed by
    /// [`WindowId`] because that is what the hub names in a request.
    pub fn window_id(&self, identity: &WindowIdentity) -> Option<WindowId> {
        self.catalog.window(self.keys.get(identity).copied()?)
    }

    /// The identity a wire id was given, if it is still catalogued.
    ///
    /// The reverse of [`Self::window_id`], and the lookup a binding refresh
    /// needs: an unmapped window is not in the compositor's space, so its
    /// identity can only come from the catalog.
    pub fn identity(&self, window: WindowId) -> Option<&WindowIdentity> {
        self.keys.iter().find_map(|(identity, key)| {
            (self.catalog.window(*key) == Some(window)).then_some(identity)
        })
    }

    /// The process-local key a catalogued window holds.
    ///
    /// Read by the tests; a later task that keys buffer state by window wants
    /// the key rather than the id, so the accessor stays.
    #[allow(dead_code)]
    pub fn key(&self, identity: &WindowIdentity) -> Option<WindowKey> {
        self.keys.get(identity).copied()
    }

    /// Whether there is still a connection to publish on.
    ///
    /// The tests assert that a failed send drops the client; production code
    /// does not branch on it, because the catalog works either way.
    #[allow(dead_code)]
    pub fn is_connected(&self) -> bool {
        self.sink.is_some()
    }

    /// Send each change in order; a failed send drops the sink, not the state.
    fn dispatch(&mut self, changes: Vec<CatalogChange>) {
        for change in changes {
            let message = match change {
                CatalogChange::Opened(info) => WindowIpc::Opened(info),
                CatalogChange::Changed(info) => WindowIpc::Changed(info),
                CatalogChange::Closed(window) => WindowIpc::Closed(window),
                CatalogChange::PrimaryChanged(window) => WindowIpc::Primary(window),
            };
            // A message a live-but-full socket refused is lost, not fatal; a
            // message whose failure means the hub is gone ends the connection.
            if !self.send_one(message) {
                return;
            }
        }
    }

    /// Send one message, and say whether the connection survives it.
    ///
    /// A full socket is not a dead hub: this one message is lost and the next
    /// `Changed` carries the whole record, so a metadata update repairs itself.
    /// Only the errors a closed peer produces drop the sink; without a sink the
    /// catalog keeps every window and the compositor is unaffected.
    fn send_one(&mut self, message: WindowIpc) -> bool {
        let Some(sink) = self.sink.as_mut() else {
            return false;
        };
        if let Err(error) = sink.send_message(&message, &[]) {
            if !hub_is_gone(&error) {
                tracing::debug!(%error, "window IPC send failed; the hub stays connected");
                return true;
            }
            tracing::warn!(
                %error,
                "window IPC send failed — catalog publishing disabled for this session"
            );
            self.sink = None;
            return false;
        }
        true
    }
}

impl CatalogPublisher<WindowIpcClient> {
    /// A publisher with no hub: every catalog call still works, nothing is sent.
    pub fn disabled() -> Self {
        Self::with_sink(None)
    }
}

// ── Request/ack reader ─────────────────────────────────────────

/// Whether a send failure means the peer is gone rather than merely full.
///
/// The socket is non-blocking: a hub that stops reading fills it and every send
/// reports `EAGAIN` (`EWOULDBLOCK`). Treating that as a disconnect would drop a
/// healthy hub because it hiccuped, so only the errors a closed connection
/// produces disconnect — `EPIPE`/`ECONNRESET`/`ECONNABORTED` from a peer that
/// has gone, `NotConnected`/`UnexpectedEof` from one that never answered. Every
/// other error keeps the sink and loses one message.
fn hub_is_gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::UnexpectedEof
    )
}

/// How many datagrams one wakeup drains before returning to the compositor.
///
/// A level-triggered source fires again if anything is left, so a bounded loop
/// costs nothing and guarantees a hub that floods requests cannot starve a
/// frame: 64 messages is more than a catalog plus a request/ack exchange and
/// far less than a millisecond of work.
const MAX_DATAGRAMS_PER_WAKEUP: usize = 64;

/// Read every datagram the hub has queued and apply it to the export state.
///
/// The socket is a calloop source, so a hub that sends nothing costs one poll
/// entry and a hub that sends a burst is drained in one callback. The socket is
/// non-blocking, so a short read returns `WouldBlock` and the loop returns to
/// the compositor: a request cannot stall a frame.
///
/// Returns the calloop action. `Remove` means the hub is gone — a closed
/// connection, a socket error, or a datagram this build refuses. The reader
/// and the send path are both dropped; the catalog keeps every window and the
/// compositor keeps running, exactly as it does when the hub was never there.
pub fn service_window_ipc<S: HubWindowTarget>(socket: &UnixDatagram, state: &mut S) -> PostAction {
    let mut buf = vec![0u8; MAX_WINDOW_IPC];
    let mut drained = 0usize;
    loop {
        match recv_window_ipc(socket, &mut buf) {
            Ok((message, fds)) => {
                // Every host → compositor message carries none. The descriptors
                // are dropped with `fds`, so an unexpected one is closed rather
                // than leaked.
                if !fds.is_empty() {
                    tracing::warn!(
                        count = fds.len(),
                        "window IPC: the hub sent descriptors with a message that defines none"
                    );
                }
                match message {
                    WindowIpc::BufferRequest(window) => {
                        // Recorded whether or not the window can be a source.
                        // The commit path is the one place that knows, and it
                        // exports nothing for a window whose `sources` is
                        // `NONE`; deciding here as well would mean a request
                        // that arrives one commit too early is lost for good.
                        //
                        // A window that has already committed does not wait
                        // for another commit: offering the buffer it shows now
                        // is what lets an idle terminal or a paused game stream
                        // at all.
                        state.request_buffer(window);
                        state.offer_committed_buffer(window);
                        tracing::debug!(window, "window IPC: buffer export requested");
                    }
                    WindowIpc::BufferCancel(window) => {
                        state.cancel_buffer(window);
                        tracing::debug!(window, "window IPC: buffer export cancelled");
                    }
                    WindowIpc::BufferAck { window, seq } => {
                        if state.acknowledge_buffer(window, seq) {
                            tracing::trace!(window, seq, "window IPC: frame acknowledged");
                        }
                    }
                    other => tracing::warn!(
                        kind = other.kind(),
                        "window IPC: the hub sent a message only the compositor sends"
                    ),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return PostAction::Continue;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                // A connected seqpacket socket reads zero bytes when the peer
                // hangs up, which is a truncated message here. Both that and a
                // real error mean there is nobody left to answer.
                tracing::warn!(
                    %error,
                    "window IPC read failed — window buffer requests disabled for this session"
                );
                // Requests and holds must go with the connection: a hold whose
                // ack can never arrive would pin a client's buffer, and the
                // client would block in `wl_buffer` reuse for the session.
                state.disconnect();
                return PostAction::Remove;
            }
        }

        drained += 1;
        if drained >= MAX_DATAGRAMS_PER_WAKEUP {
            // Level-triggered: the source fires again immediately while more is
            // waiting, so control returns to the compositor in bounded time.
            return PostAction::Continue;
        }
    }
}

#[cfg(test)]
mod catalog_tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use nesprotocol::v4::control::{CaptureSources, WindowInfo};
    use nesprotocol::v4::window_ipc::{MAX_WINDOW_IPC, decode_window_ipc};

    use super::*;

    /// A sink that records what it was given, or refuses everything.
    struct RecordingSink {
        sent: Rc<RefCell<Vec<WindowIpc>>>,
        fail: bool,
    }

    impl CatalogSink for RecordingSink {
        fn send_message(&mut self, message: &WindowIpc, _fds: &[RawFd]) -> io::Result<()> {
            if self.fail {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "hub went away"));
            }
            self.sent.borrow_mut().push(message.clone());
            Ok(())
        }
    }

    fn recorder() -> (RecordingSink, Rc<RefCell<Vec<WindowIpc>>>) {
        let sent = Rc::new(RefCell::new(Vec::new()));
        (
            RecordingSink {
                sent: sent.clone(),
                fail: false,
            },
            sent,
        )
    }

    /// The picture a layer binding carries in these tests.
    fn layer_format() -> LayerFormat {
        LayerFormat {
            codec_id: nesprotocol::v4::codec::CODEC_ID_H264,
            width: 1280,
            height: 720,
            fps: 60,
            bit_depth: 8,
            chroma: 0,
        }
    }

    fn meta(title: &str, width: u32, height: u32) -> WindowMeta {
        WindowMeta {
            title: title.to_owned(),
            width,
            height,
            ..WindowMeta::default()
        }
    }

    fn meta_focused(title: &str, width: u32, height: u32, focused: bool) -> WindowMeta {
        WindowMeta {
            focused,
            ..meta(title, width, height)
        }
    }

    fn subsurface(mapped: bool, children: Vec<SurfaceNode>) -> SurfaceNode {
        SurfaceNode { mapped, children }
    }

    #[test]
    fn a_named_key_becomes_a_nonzero_window_id() {
        let (sink, sent) = recorder();
        let mut publisher = CatalogPublisher::with_sink(Some(sink));
        let identity = WindowIdentity::x11(0x2a);

        let id = publisher
            .open(&identity, meta("Game", 1280, 720), false)
            .expect("a mapped window is catalogued");
        assert_ne!(id, 0, "zero is not a window id");
        assert_eq!(publisher.window_id(&identity), Some(id));
        assert!(
            publisher.key(&identity).is_some(),
            "the named key stays with the window"
        );

        match sent.borrow().as_slice() {
            [WindowIpc::Opened(info)] => {
                assert_eq!(info.id, id);
                assert_eq!(info.title, "Game");
                assert_eq!((info.width, info.height), (1280, 720));
            }
            other => panic!("expected one Opened, got {other:?}"),
        }

        // Cataloguing the same window again must not mint a second identity.
        assert_eq!(
            publisher.open(&identity, meta("Game", 1280, 720), false),
            Some(id)
        );
        assert_eq!(sent.borrow().len(), 1, "a repeat map is not a second open");
    }

    #[test]
    fn an_overlay_surface_is_marked_has_overlays() {
        let plain = WindowFacts {
            size: Some((1280, 720)),
            ..WindowFacts::default()
        };
        assert!(
            !meta_from_facts(&plain, (1920, 1080), false).has_overlays,
            "one surface is not an overlay"
        );

        let mapped = WindowFacts {
            subsurfaces: vec![subsurface(true, Vec::new())],
            ..plain.clone()
        };
        assert!(
            meta_from_facts(&mapped, (1920, 1080), false).has_overlays,
            "a mapped subsurface is a second surface tree"
        );

        let nested = WindowFacts {
            subsurfaces: vec![subsurface(false, vec![subsurface(true, Vec::new())])],
            ..plain
        };
        assert!(
            meta_from_facts(&nested, (1920, 1080), false).has_overlays,
            "a mapped subsurface below an unmapped one still counts"
        );
    }

    #[test]
    fn an_unmapped_child_is_not_an_overlay() {
        let facts = WindowFacts {
            subsurfaces: vec![subsurface(false, vec![subsurface(false, Vec::new())])],
            ..WindowFacts::default()
        };
        assert!(
            !meta_from_facts(&facts, (1920, 1080), false).has_overlays,
            "a child with no committed buffer is not presented, so it is not an overlay"
        );
    }

    #[test]
    fn a_committed_size_wins_over_the_output_size() {
        let committed = WindowFacts {
            size: Some((1280, 720)),
            ..WindowFacts::default()
        };
        let meta = meta_from_facts(&committed, (1920, 1080), false);
        assert_eq!(
            (meta.width, meta.height),
            (1280, 720),
            "the window's committed logical size is what is presented"
        );

        let before_buffer = WindowFacts {
            size: None,
            ..committed
        };
        let meta = meta_from_facts(&before_buffer, (1920, 1080), false);
        assert_eq!(
            (meta.width, meta.height),
            (1920, 1080),
            "the output size is the pre-buffer fallback"
        );
    }

    #[test]
    fn metadata_change_sends_changed_once() {
        let (sink, sent) = recorder();
        let mut publisher = CatalogPublisher::with_sink(Some(sink));
        let identity = WindowIdentity::x11(7);

        let id = publisher
            .open(&identity, meta("Game", 1280, 720), false)
            .expect("catalogued");
        assert_eq!(sent.borrow().len(), 1, "the open is the first message");

        publisher.refresh(&identity, meta("Game", 1280, 720), false);
        assert_eq!(
            sent.borrow().len(),
            1,
            "an identical record must not send Changed"
        );

        publisher.refresh(&identity, meta("Game — paused", 1280, 720), false);
        match sent.borrow().last() {
            Some(WindowIpc::Changed(info)) => {
                assert_eq!(info.id, id, "a metadata change must not mint an id");
                assert_eq!(info.title, "Game — paused");
            }
            other => panic!("expected one Changed, got {other:?}"),
        }
        assert_eq!(sent.borrow().len(), 2, "exactly one Changed");

        publisher.refresh(&identity, meta("Game — paused", 1280, 720), false);
        assert_eq!(
            sent.borrow().len(),
            2,
            "repeating the same record must not send again"
        );
    }

    #[test]
    fn unmap_sends_closed_and_releases_the_key() {
        let (sink, sent) = recorder();
        let mut publisher = CatalogPublisher::with_sink(Some(sink));
        let identity = WindowIdentity::x11(9);

        let id = publisher
            .open(&identity, meta("Doomed", 640, 480), false)
            .expect("catalogued");
        let key = publisher.key(&identity).expect("a key was assigned");

        assert!(publisher.close(&identity));
        assert_eq!(sent.borrow().last(), Some(&WindowIpc::Closed(id)));
        assert_eq!(publisher.window_id(&identity), None);
        assert_eq!(
            publisher.key(&identity),
            None,
            "the key mapping is released"
        );

        assert!(!publisher.close(&identity), "a second close is a no-op");
        assert_eq!(sent.borrow().len(), 2, "no second Closed");

        let reopened = publisher
            .open(&identity, meta("Doomed again", 640, 480), false)
            .expect("the window may come back");
        assert_ne!(reopened, id, "a retired id is never reused");
        assert_ne!(
            publisher.key(&identity).expect("a new key"),
            key,
            "a released key is not reused either"
        );
    }

    #[test]
    fn an_x11_unmap_and_remap_keeps_the_id_and_the_entry() {
        let (sink, sent) = recorder();
        let mut publisher = CatalogPublisher::with_sink(Some(sink));
        let identity = WindowIdentity::x11(0x11);

        let id = publisher
            .open(&identity, meta_focused("Game", 1280, 720, true), true)
            .expect("catalogued");
        assert_eq!(sent.borrow().len(), 2, "Opened, then the primary hint");

        // An X11 client fullscreening or minimising unmaps the window and maps
        // it again. The entry stays and only `focused` changes; the hint is
        // cleared because nothing is presented any more.
        publisher.refresh(&identity, meta_focused("Game", 1280, 720, false), false);
        publisher.set_primary(None);
        assert_eq!(
            publisher.window_id(&identity),
            Some(id),
            "an unmap is not a close"
        );
        assert_eq!(
            sent.borrow().last(),
            Some(&WindowIpc::Primary(None)),
            "the hint is cleared while the entry stays"
        );
        let after_unmap = sent.borrow().len();

        // The remap must not mint a second id or a second Opened.
        assert_eq!(
            publisher.open(&identity, meta_focused("Game", 1280, 720, true), true),
            Some(id)
        );
        let messages = sent.borrow();
        assert_eq!(
            messages.len(),
            after_unmap + 2,
            "focused again, plus the hint: {messages:?}"
        );
        match &messages[messages.len() - 2] {
            WindowIpc::Changed(info) => {
                assert_eq!(info.id, id);
                assert!(info.focused, "a remapped window is presented again");
            }
            other => panic!("expected Changed on remap, got {other:?}"),
        }
        assert_eq!(messages.last(), Some(&WindowIpc::Primary(Some(id))));
        assert!(
            !messages[after_unmap..]
                .iter()
                .any(|message| matches!(message, WindowIpc::Opened(_) | WindowIpc::Closed(_))),
            "a remap is neither a second open nor a close: {messages:?}"
        );
    }

    #[test]
    fn a_failed_send_drops_the_client_and_keeps_the_catalog() {
        let sink = RecordingSink {
            sent: Rc::new(RefCell::new(Vec::new())),
            fail: true,
        };
        let mut publisher = CatalogPublisher::with_sink(Some(sink));
        let identity = WindowIdentity::x11(11);

        let id = publisher
            .open(&identity, meta("Game", 1280, 720), false)
            .expect("the catalog still records the window");
        assert!(!publisher.is_connected(), "a failed send drops the client");
        assert_eq!(
            publisher.window_id(&identity),
            Some(id),
            "the catalog does not depend on the hub"
        );

        // Nothing after the failure panics or retries the dropped client.
        publisher.refresh(&identity, meta("Game", 1280, 720), true);
        assert!(publisher.close(&identity));
    }

    /// A listening `SOCK_SEQPACKET` socket at `path`, so a test can be the hub.
    fn listening_hub(path: &Path) -> UnixDatagram {
        let fd =
            unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
        assert!(fd >= 0, "socket: {}", io::Error::last_os_error());
        // SAFETY: `fd` is a fresh descriptor owned here.
        let socket = unsafe { UnixDatagram::from_raw_fd(fd) };
        let (address, length) = socket_address(path).expect("a test socket path");
        // SAFETY: `address`/`length` name the socket this test just created.
        let bound = unsafe {
            libc::bind(
                socket.as_raw_fd(),
                &address as *const libc::sockaddr_un as *const libc::sockaddr,
                length,
            )
        };
        assert_eq!(bound, 0, "bind: {}", io::Error::last_os_error());
        assert_eq!(
            unsafe { libc::listen(socket.as_raw_fd(), 1) },
            0,
            "listen: {}",
            io::Error::last_os_error()
        );
        socket
    }

    /// A layer mapping is transport, not metadata: the catalog `Changed` says
    /// the window advertises `LAYER`, and these two messages say whose frames
    /// carry it and when that stops.
    #[test]
    fn a_layer_mapping_is_announced_to_the_hub() {
        let (sink, sent) = recorder();
        let mut publisher = CatalogPublisher::with_sink(Some(sink));
        let identity = WindowIdentity::x11(21);

        let id = publisher
            .open(&identity, meta("Game", 1280, 720), false)
            .expect("catalogued");
        sent.borrow_mut().clear();

        publisher.set_sources(
            &identity,
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
        );
        publisher.announce_layer(&identity, 4_242, layer_format());
        match sent.borrow().as_slice() {
            [
                WindowIpc::Changed(info),
                WindowIpc::LayerStream {
                    window,
                    pid,
                    format,
                },
            ] => {
                assert_eq!(info.id, id);
                assert_eq!(
                    info.sources,
                    CaptureSources::COMPOSITOR | CaptureSources::LAYER,
                    "the record says which sources the window has"
                );
                assert_eq!(*window, id);
                assert_eq!(*pid, 4_242, "the process the layer runs in");
                assert_eq!(*format, layer_format(), "and the picture it produces");
            }
            other => panic!("expected the record then the attribution, got {other:?}"),
        }

        sent.borrow_mut().clear();
        publisher.announce_layer_gone(&identity);
        assert_eq!(
            sent.borrow().as_slice(),
            &[WindowIpc::LayerGone { window: id }],
            "the window keeps its id when only the layer goes"
        );

        // A window that is not catalogued has no id to name, so nothing is
        // sent for it — there is nothing a hub could retract.
        publisher.close(&identity);
        sent.borrow_mut().clear();
        publisher.announce_layer(&identity, 4_242, layer_format());
        publisher.announce_layer_gone(&identity);
        assert!(sent.borrow().is_empty());
    }

    #[test]
    fn a_client_sends_one_datagram_to_a_listening_hub() {
        let path = std::env::temp_dir().join(format!(
            "nescope-window-ipc-{}-listen.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = listening_hub(&path);

        let client = WindowIpcClient::connect(&path).expect("the advertised hub is listening");
        let info = WindowInfo {
            id: 1,
            title: "Game".to_owned(),
            app_id: Some("org.example.Game".to_owned()),
            role: WindowRole::Regular,
            width: 1280,
            height: 720,
            focused: true,
            fullscreen: false,
            primary: true,
            sources: CaptureSources::NONE,
            has_overlays: false,
        };
        let message = WindowIpc::Opened(info);
        client.send(&message, &[]).expect("sends one datagram");

        // SAFETY: no address is wanted; the listener is blocking and one
        // connection is queued.
        let accepted = unsafe {
            libc::accept(
                listener.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert!(accepted >= 0, "accept: {}", io::Error::last_os_error());
        // SAFETY: `accepted` is a new descriptor owned here.
        let accepted = unsafe { UnixDatagram::from_raw_fd(accepted) };
        let mut buf = vec![0u8; MAX_WINDOW_IPC];
        let got = accepted.recv(&mut buf).expect("the hub receives");
        assert_eq!(
            decode_window_ipc(&buf[..got]).expect("the datagram is the window IPC message"),
            message,
            "a real SOCK_SEQPACKET hub sees exactly the message that was sent"
        );

        drop(accepted);
        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_missing_hub_is_an_error_not_a_panic() {
        let path = std::env::temp_dir().join("nescope-window-ipc-missing-hub.sock");
        let _ = std::fs::remove_file(&path);
        assert!(
            WindowIpcClient::connect(&path).is_err(),
            "a hub that is not listening must be a plain error"
        );
    }

    /// One end for the compositor's reader, one for the hub writing to it.
    fn seqpacket_pair() -> (UnixDatagram, UnixDatagram) {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` holds two integers for `socketpair` to fill.
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                    0,
                    fds.as_mut_ptr(),
                )
            },
            0,
            "socketpair: {}",
            io::Error::last_os_error()
        );
        // SAFETY: both descriptors were just created for this test.
        unsafe {
            (
                UnixDatagram::from_raw_fd(fds[0]),
                UnixDatagram::from_raw_fd(fds[1]),
            )
        }
    }

    #[derive(Default)]
    struct RecordingTarget {
        calls: Vec<(&'static str, WindowId, Option<u32>)>,
    }

    impl HubWindowTarget for RecordingTarget {
        fn request_buffer(&mut self, window: WindowId) {
            self.calls.push(("request", window, None));
        }

        fn offer_committed_buffer(&mut self, window: WindowId) {
            self.calls.push(("offer", window, None));
        }

        fn cancel_buffer(&mut self, window: WindowId) {
            self.calls.push(("cancel", window, None));
        }

        fn acknowledge_buffer(&mut self, window: WindowId, seq: u32) -> bool {
            self.calls.push(("ack", window, Some(seq)));
            true
        }

        fn disconnect(&mut self) {
            self.calls.push(("disconnect", 0, None));
        }
    }

    /// A request must also offer the buffer the window already shows: without
    /// that second step a static window never commits again and the hub waits
    /// forever for a frame that is already on screen.
    #[test]
    fn a_buffer_request_records_the_request_and_offers_the_committed_buffer() {
        let (reader, hub) = seqpacket_pair();
        let mut target = RecordingTarget::default();

        send_window_ipc(&hub, &WindowIpc::BufferRequest(7), &[]).expect("the hub writes a request");
        assert_eq!(
            service_window_ipc(&reader, &mut target),
            PostAction::Continue
        );
        assert_eq!(
            target.calls,
            vec![("request", 7, None), ("offer", 7, None)],
            "the request is recorded and the current buffer is offered in the same datagram"
        );

        send_window_ipc(&hub, &WindowIpc::BufferCancel(7), &[]).expect("cancel");
        send_window_ipc(&hub, &WindowIpc::BufferAck { window: 7, seq: 3 }, &[]).expect("ack");
        assert_eq!(
            service_window_ipc(&reader, &mut target),
            PostAction::Continue
        );
        assert_eq!(
            target.calls[2..],
            [("cancel", 7, None), ("ack", 7, Some(3))],
            "the other hub messages keep their meaning"
        );
    }
}
