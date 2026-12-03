//! Smithay protocol handler implementations for nescope.
//!
//! - `CompositorHandler` on `NescopeState`
//! - `XdgShellHandler` on `NescopeState`
//! - `SeatHandler` on `NescopeState`
//! - `XwmHandler` on `CalloopData` (calloop dispatch type) + stub on `NescopeState`
//! - All delegate macros

use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::renderer::utils::on_commit_buffer_handler;
use smithay::desktop::{PopupKind, Window, find_popup_root_surface};
use smithay::input::pointer::{CursorImageStatus, PointerHandle};
use smithay::input::{Seat, SeatHandler, SeatState};
use smithay::output::Output;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::wl_buffer;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_seat::WlSeat;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Serial};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, SurfaceAttributes,
    is_sync_subsurface, with_states,
};
use smithay::wayland::dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier};
use smithay::wayland::output::OutputHandler;
use smithay::wayland::pointer_constraints::{PointerConstraintsHandler, with_pointer_constraint};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::selection::SelectionHandler;
use smithay::wayland::selection::data_device::{
    ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
};
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XDG_POPUP_ROLE, XdgShellHandler, XdgShellState,
};
use smithay::wayland::shm::{ShmHandler, ShmState, with_buffer_contents};
use smithay::wayland::xwayland_shell::{XWaylandShellHandler, XWaylandShellState};
use smithay::xwayland::xwm::{Reorder, ResizeEdge, WmWindowProperty, XwmId};
use smithay::xwayland::{X11Surface, X11Wm, XWaylandClientData, XwmHandler};

use crate::focus::KeyboardFocusTarget;
use crate::state::{CalloopData, ClientState, NescopeState};
use crate::window_ipc::WindowIdentity;

// ===========================================================================
// BufferHandler / ShmHandler
// ===========================================================================

impl BufferHandler for NescopeState {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for NescopeState {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

// ===========================================================================
// CompositorHandler
// ===========================================================================

impl CompositorHandler for NescopeState {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(
        &self,
        client: &'a smithay::reexports::wayland_server::Client,
    ) -> &'a CompositorClientState {
        if let Some(state) = client.get_data::<ClientState>() {
            return &state.compositor_state;
        }
        if let Some(state) = client.get_data::<XWaylandClientData>() {
            return &state.compositor_state;
        }
        panic!("Client has neither ClientState nor XWaylandClientData");
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);

        // A popup becomes mapped on its first commit after it has a parent.
        // This is the only place that knows: `window_has_overlays` reads the
        // tree this keeps, and a popup that never commits a buffer is not an
        // overlay.
        self.popups.commit(surface);

        // A popup is not in the compositor's surface tree, so its commit does
        // not walk up to the toplevel the way a subsurface's does below. Re-read
        // the window it belongs to here, or the window would keep advertising
        // the sources it had when the menu opened.
        if smithay::wayland::compositor::get_role(surface) == Some(XDG_POPUP_ROLE) {
            self.refresh_popup_owner(surface);
        }

        self.hdr.commit(surface);

        if is_sync_subsurface(surface) {
            return;
        }

        // A commit can land on a subsurface; walk up to the root of the
        // surface tree to find the window it belongs to. Pacing the whole
        // tree from the root keeps a client's sub-surfaces on the same
        // frame as its main surface, which is what the client is asking
        // for when it calls wl_surface.frame on any of them.
        let root = {
            let mut s = surface.clone();
            while let Some(parent) = smithay::wayland::compositor::get_parent(&s) {
                s = parent;
            }
            s
        };

        let Some(window) = self
            .space
            .elements()
            .find(|w| shows_surface(w, &root))
            .cloned()
        else {
            return;
        };

        // Frame-callback pacing and presentation feedback stay toplevel-only:
        // an X11 window's commits arrive on XWayland's surface and are paced by
        // the X11 side, exactly as before this task.
        if window.toplevel().is_some() {
            window.on_commit();
            self.game_frame_count += 1;
            self.present_now(&root, &window);
        }

        // A commit is where title, app id, fullscreen and the surface tree
        // become current, so it is also where the catalog re-reads them. The
        // catalog sends `Changed` only if a field actually differs.
        let focused = self.window_has_keyboard_focus(&window);
        self.publish_changed(&window, focused);

        // And it is the only moment a new buffer exists: the export path reads
        // the just-committed buffer, publishes whether the window is a
        // compositor source, and exports one frame when the hub asked for it.
        self.publish_committed_buffer(&window);
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        self.hdr.surface_destroyed(surface);
        // A destroyed popup must not keep its window off the layer path. The
        // root is read before `cleanup` drops the tracker's copy: after it the
        // popup is no longer findable, and the window's record would stay stale
        // until its next commit.
        let popup_root = (smithay::wayland::compositor::get_role(surface) == Some(XDG_POPUP_ROLE))
            .then(|| popup_root_surface(surface))
            .flatten();
        self.popups.cleanup();
        if let Some(root) = popup_root {
            self.refresh_window_at_root(&root);
        }
    }
}

// ===========================================================================
// DmabufHandler — accept everything; nescope never imports the buffers itself
// ===========================================================================

impl DmabufHandler for NescopeState {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        _dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        // Accept unconditionally — the nescapture layer reads buffers
        // directly from the game's Vulkan queue; nescope doesn't need to.
        let _ = notifier.successful::<NescopeState>();
    }
}

// ===========================================================================
// XDG shell
// ===========================================================================

impl XdgShellHandler for NescopeState {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        // Tell the toplevel to fill the entire virtual output.
        surface.with_pending_state(|state| {
            state.size = Some((self.width as i32, self.height as i32).into());
        });
        surface.send_configure();

        let window = Window::new_wayland_window(surface);
        self.space.map_element(window.clone(), (0, 0), false);
        self.set_keyboard_focus_to_window(&window);
        // Map is the moment the window becomes selectable. `focused` is read
        // back from the seat rather than assumed: it is the same fact the
        // catalog will report on the next commit.
        let focused = self.window_has_keyboard_focus(&window);
        self.publish_opened(&window, focused);
        tracing::debug!("New XDG toplevel");
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        // Remove the dead window from the space.
        let elem = self
            .space
            .elements()
            .find(|w| {
                w.toplevel()
                    .map(|t| t.wl_surface() == surface.wl_surface())
                    .unwrap_or(false)
            })
            .cloned();

        if let Some(elem) = elem {
            // Before the element leaves the space: the catalog is keyed by the
            // window's surface, which is still readable here.
            self.publish_closed(&elem);
            self.space.unmap_elem(&elem);
            tracing::debug!("Unmapped destroyed XDG toplevel");
        }

        // Re-focus the next window (if any).
        self.determine_and_apply_focus();
    }

    // Granted, not merely acknowledged. The default answers with a configure
    // that lacks the fullscreen state, which a client reads as a refusal: Wine
    // then asks again on every window update and never treats its window as
    // fullscreen, so a game switching to exclusive fullscreen -- Control does
    // this on leaving its title screen -- stalls in the transition and stays
    // where it was. Wine also scales an emulated display mode up to the output
    // only for a fullscreen window.
    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        surface.with_pending_state(|state| {
            state.states.set(xdg_toplevel::State::Fullscreen);
            state.size = Some((self.width as i32, self.height as i32).into());
        });
        surface.send_configure();
    }

    // Still the size of the output: there is nowhere else for a window to be.
    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|state| {
            state.states.unset(xdg_toplevel::State::Fullscreen);
        });
        surface.send_configure();
    }

    // A popup is a second surface tree over its toplevel, and the layer
    // captures the toplevel's main swapchain, which cannot contain it. nescope
    // does not composite, so the only thing it owes the popup is a configure (a
    // client maps nothing it was not configured) and a place in the window's
    // overlay record — which is what keeps that window off the layer path.
    // Positioning and grabs are not implemented: there is no output layout to
    // place a menu against.
    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        let geometry = positioner.get_geometry();
        surface.with_pending_state(|state| {
            state.geometry = geometry;
        });
        if let Err(error) = surface.send_configure() {
            tracing::warn!(%error, "popup configure failed; the client will not map it");
            return;
        }
        if let Err(error) = self.popups.track_popup(PopupKind::Xdg(surface)) {
            tracing::debug!(%error, "popup was destroyed before it could be tracked");
        }
    }

    fn grab(&mut self, _: PopupSurface, _: WlSeat, _: Serial) {}
    fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}
}

// ===========================================================================
// SeatHandler
// ===========================================================================

impl SeatHandler for NescopeState {
    type KeyboardFocus = KeyboardFocusTarget;
    type PointerFocus = KeyboardFocusTarget;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, _seat: &Seat<Self>, focused: Option<&KeyboardFocusTarget>) {
        let kind = focused
            .map(|f| match f {
                KeyboardFocusTarget::Window(_) => "wayland window",
                KeyboardFocusTarget::ProxiedX11 { .. } => "proxied x11",
            })
            .unwrap_or("none");
        tracing::debug!("keyboard focus changed to {kind}");

        // The catalog's `focused` flag and primary hint follow keyboard focus.
        // `focused` names the window that gained it; the sweep clears the flag
        // on every window that did not.
        let focused_window = focused.map(|target| match target {
            KeyboardFocusTarget::Window(window) => window.clone(),
            KeyboardFocusTarget::ProxiedX11 { window, .. } => window.clone(),
        });
        self.publish_focus_change(focused_window.as_ref());
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        let kind = match &image {
            CursorImageStatus::Hidden => "hidden",
            CursorImageStatus::Named(n) => {
                tracing::debug!("cursor: named({n})");
                "named"
            }
            CursorImageStatus::Surface(_) => {
                tracing::debug!("cursor: custom surface");
                "surface"
            }
        };
        tracing::trace!("cursor_image set to {kind}");

        // Try to capture custom cursor pixels from SHM buffer
        let captured = if let CursorImageStatus::Surface(ref surface) = image {
            let buffer_opt: Option<wl_buffer::WlBuffer> = with_states(surface, |data| {
                let mut attrs = data.cached_state.get::<SurfaceAttributes>();
                match attrs.current().buffer {
                    Some(BufferAssignment::NewBuffer(ref buf)) => Some(buf.clone()),
                    _ => None,
                }
            });
            buffer_opt.and_then(|buffer| {
                match with_buffer_contents(&buffer, |ptr, _len, data| {
                    let offset = data.offset as isize;
                    let src = unsafe { ptr.offset(offset) };
                    let pixel_bytes = (data.width * data.height * 4) as usize;
                    let stride = data.stride as usize;
                    let is_xrgb = data.format
                        == smithay::reexports::wayland_server::protocol::wl_shm::Format::Xrgb8888;
                    let mut rgba = vec![0u8; pixel_bytes];
                    for row in 0..data.height as usize {
                        let src_start = row * stride;
                        let dst_row = (data.height as usize - 1 - row) * data.width as usize * 4;
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                src.add(src_start),
                                rgba.as_mut_ptr().add(dst_row),
                                data.width as usize * 4,
                            );
                        }
                    }
                    if is_xrgb {
                        for px in rgba.chunks_exact_mut(4) {
                            px[3] = 255;
                        }
                    }
                    let preview = if rgba.len() >= 16 {
                        &rgba[..16]
                    } else {
                        &rgba[..]
                    };
                    tracing::debug!(
                        "cursor: captured {}x{} xrgb={} preview={:02x?}",
                        data.width,
                        data.height,
                        is_xrgb,
                        preview,
                    );
                    nesprotocol::input::CursorImageData {
                        x: 0.0,
                        y: 0.0,
                        width: data.width as u16,
                        height: data.height as u16,
                        hotspot_x: 0,
                        hotspot_y: 0,
                        rgba,
                    }
                }) {
                    Ok(d) => Some(d),
                    Err(_) => {
                        tracing::debug!("cursor: surface buffer is not SHM, using box fallback");
                        None
                    }
                }
            })
        } else {
            None
        };

        self.cursor_image_data = captured;
        self.cursor_image_sent = false; // allow re-send for new cursor surface
        if self.cursor_image_data.is_some() {
            tracing::debug!(
                "cursor: captured custom image {}x{} (BGRA)",
                self.cursor_image_data.as_ref().unwrap().width,
                self.cursor_image_data.as_ref().unwrap().height,
            );
        }

        self.cursor_status = image;
    }

    fn led_state_changed(&mut self, _: &Seat<Self>, _: smithay::input::keyboard::LedState) {}
}

// ===========================================================================
// Selection / data device
// ===========================================================================

impl SelectionHandler for NescopeState {
    type SelectionUserData = ();
}
impl DataDeviceHandler for NescopeState {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}
impl ClientDndGrabHandler for NescopeState {}
impl ServerDndGrabHandler for NescopeState {}

// ===========================================================================
// Output
// ===========================================================================

impl OutputHandler for NescopeState {
    fn output_bound(&mut self, _output: Output, _wl_output: WlOutput) {}
}

// ===========================================================================
// Pointer constraints
// ===========================================================================

impl PointerConstraintsHandler for NescopeState {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        if let Some(focus) = pointer.current_focus() {
            if focus.wl_surface().as_deref() == Some(surface) {
                with_pointer_constraint(surface, pointer, |c| {
                    if let Some(c) = c {
                        c.activate();
                    }
                });
            }
        }
    }

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        if with_pointer_constraint(surface, pointer, |c| c.is_some_and(|c| c.is_active())) {
            use smithay::wayland::seat::WaylandFocus;
            let origin = self
                .space
                .elements()
                .find_map(|w| (w.wl_surface().as_deref() == Some(surface)).then(|| w.geometry()))
                .unwrap_or_default()
                .loc
                .to_f64();
            pointer.set_location(origin + location);
        }
    }
}

// ===========================================================================
// XWayland shell
// ===========================================================================

impl XWaylandShellHandler for NescopeState {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.xwayland_shell_state
    }

    fn surface_associated(&mut self, _xwm: XwmId, _wl_surface: WlSurface, surface: X11Surface) {
        tracing::debug!(window_id = surface.window_id(), "X11 surface associated");
        self.determine_and_apply_focus();
    }
}

impl XWaylandShellHandler for CalloopData {
    fn xwayland_shell_state(&mut self) -> &mut XWaylandShellState {
        &mut self.state.xwayland_shell_state
    }

    fn surface_associated(&mut self, xwm: XwmId, wl_surface: WlSurface, surface: X11Surface) {
        XWaylandShellHandler::surface_associated(&mut self.state, xwm, wl_surface, surface);
    }
}

// ===========================================================================
// XwmHandler — real implementation on CalloopData
// ===========================================================================

impl XwmHandler for CalloopData {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.state.xwm.as_mut().expect("XWM not initialized")
    }

    fn new_window(&mut self, _xwm: XwmId, window: X11Surface) {
        tracing::debug!(
            window_id = window.window_id(),
            title = ?window.title(),
            "New X11 window"
        );
    }

    fn new_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        tracing::debug!(
            window_id = window.window_id(),
            "New override-redirect window"
        );
    }

    fn map_window_request(&mut self, _xwm: XwmId, window: X11Surface) {
        tracing::debug!(
            title = ?window.title(),
            class = ?window.class(),
            "X11 map_window_request"
        );
        let geo = Rectangle::new(
            (0, 0).into(),
            (self.state.width as i32, self.state.height as i32).into(),
        );
        if let Err(e) = window.configure(geo) {
            tracing::warn!("configure failed: {e}");
        }
        if let Err(e) = window.set_mapped(true) {
            tracing::error!("set_mapped failed: {e}");
            return;
        }
        let win = Window::new_x11_window(window);
        self.state.space.map_element(win.clone(), (0, 0), true);
        self.state.determine_and_apply_focus();
        // After focus: `determine_and_apply_focus` picks the game window, and
        // it may not be this one. Reading the seat back keeps the catalog's
        // primary hint from disagreeing with the keyboard.
        let focused = self.state.window_has_keyboard_focus(&win);
        self.state.publish_opened(&win, focused);
    }

    fn mapped_override_redirect_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let location = window.geometry().loc;
        let win = Window::new_x11_window(window);
        self.state.space.map_element(win, location, false);
    }

    fn unmapped_window(&mut self, _xwm: XwmId, window: X11Surface) {
        let was_focused = Some(window.window_id()) == self.state.focused_x11_window;

        let elem = self
            .state
            .space
            .elements()
            .find(|e| e.x11_surface().map(|x| x == &window).unwrap_or(false))
            .cloned();

        if let Some(elem) = elem {
            // Sources first. The catalog sends each `Changed` as a whole record,
            // so publishing focus last means the final record a hub sees for a
            // hidden window is `sources = NONE, focused = false` — never a
            // hidden entry still claiming `COMPOSITOR`.
            self.state.publish_window_hidden(&elem);
            // X11 clients unmap and remap on fullscreen and minimise
            // transitions; the window still exists. The catalog keeps the entry
            // and the id, and only `focused` changes. `destroyed_window` is the
            // only actual close.
            self.state.publish_changed(&elem, false);
            self.state.space.unmap_elem(&elem);
        }

        if !window.is_override_redirect() {
            let _ = window.set_mapped(false);
        }

        if was_focused {
            self.state.focused_x11_window = None;
            self.state.determine_and_apply_focus();
        }

        if self.state.space.elements().next().is_none() {
            // Nothing is presented any more. Hidden entries stay catalogued,
            // but none of them may hold the primary hint while every `focused`
            // flag is false.
            self.state.publish_focus_change(None);
        }
    }

    fn destroyed_window(&mut self, _xwm: XwmId, window: X11Surface) {
        // A destroyed window is not always unmapped first, so this is the
        // second place a catalog entry can end. Closing twice is harmless.
        self.state
            .publish_closed_identity(&WindowIdentity::x11(window.window_id()));
    }

    fn configure_request(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        _x: Option<i32>,
        _y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
        _reorder: Option<Reorder>,
    ) {
        // Honor size requests within reason but always keep position at (0,0).
        let mut geo = window.geometry();
        if let Some(w) = w {
            geo.size.w = w as i32;
        }
        if let Some(h) = h {
            geo.size.h = h as i32;
        }
        let _ = window.configure(geo);
    }

    fn configure_notify(
        &mut self,
        _xwm: XwmId,
        window: X11Surface,
        geometry: Rectangle<i32, Logical>,
        _above: Option<u32>,
    ) {
        let target_elem = self
            .state
            .space
            .elements()
            .find(|e| e.x11_surface().map(|x| x == &window).unwrap_or(false))
            .cloned();

        if let Some(elem) = target_elem {
            self.state.space.map_element(elem, geometry.loc, false);
        }
    }

    fn property_notify(&mut self, _xwm: XwmId, window: X11Surface, property: WmWindowProperty) {
        // Only recalculate focus when the window class changes (steam_app_* detection).
        if matches!(property, WmWindowProperty::Class) {
            self.state.determine_and_apply_focus();
        }

        // Properties that feed the catalog's record. A title or class change
        // is metadata, not a remap, so it refreshes in place and keeps the id.
        if matches!(
            property,
            WmWindowProperty::Title
                | WmWindowProperty::Class
                | WmWindowProperty::TransientFor
                | WmWindowProperty::WindowType
        ) {
            let element = self
                .state
                .space
                .elements()
                .find(|e| e.x11_surface().map(|x| x == &window).unwrap_or(false))
                .cloned();
            if let Some(element) = element {
                let focused = self.state.window_has_keyboard_focus(&element);
                self.state.publish_changed(&element, focused);
            }
        }
    }

    fn resize_request(&mut self, _: XwmId, _: X11Surface, _: u32, _: ResizeEdge) {}
    fn move_request(&mut self, _: XwmId, _: X11Surface, _: u32) {}
}

// ===========================================================================
// XwmHandler stub on NescopeState
//
// `delegate_xwayland_shell!(NescopeState)` generates Dispatch impls with a
// `NescopeState: XwmHandler` bound.  Only `xwm_state()` is ever called on
// this path (surface association).  Real WM logic lives in the CalloopData impl.
// ===========================================================================

impl XwmHandler for NescopeState {
    fn xwm_state(&mut self, _xwm: XwmId) -> &mut X11Wm {
        self.xwm.as_mut().expect("XWM not initialized")
    }
    fn new_window(&mut self, _: XwmId, _: X11Surface) {}
    fn new_override_redirect_window(&mut self, _: XwmId, _: X11Surface) {}
    fn map_window_request(&mut self, _: XwmId, _: X11Surface) {}
    fn mapped_override_redirect_window(&mut self, _: XwmId, _: X11Surface) {}
    fn unmapped_window(&mut self, _: XwmId, _: X11Surface) {}
    fn destroyed_window(&mut self, _: XwmId, _: X11Surface) {}
    fn configure_request(
        &mut self,
        _: XwmId,
        _: X11Surface,
        _: Option<i32>,
        _: Option<i32>,
        _: Option<u32>,
        _: Option<u32>,
        _: Option<Reorder>,
    ) {
    }
    fn configure_notify(
        &mut self,
        _: XwmId,
        _: X11Surface,
        _: Rectangle<i32, Logical>,
        _: Option<u32>,
    ) {
    }
    fn property_notify(&mut self, _: XwmId, _: X11Surface, _: WmWindowProperty) {}
    fn resize_request(&mut self, _: XwmId, _: X11Surface, _: u32, _: ResizeEdge) {}
    fn move_request(&mut self, _: XwmId, _: X11Surface, _: u32) {}
}

// ===========================================================================
// Helpers
// ===========================================================================

/// Whether `window` presents `surface` as its root.
///
/// A Wayland window is its toplevel's wl_surface; an X11 window is the
/// wl_surface XWayland gave it. A subsurface commit walks up to the root before
/// this is asked, so a window is only ever matched by its root.
fn shows_surface(window: &Window, surface: &WlSurface) -> bool {
    if let Some(toplevel) = window.toplevel() {
        return toplevel.wl_surface() == surface;
    }
    window
        .x11_surface()
        .and_then(|x11| x11.wl_surface())
        .is_some_and(|root| &root == surface)
}

impl NescopeState {
    /// Re-read the window a popup belongs to after the popup committed.
    ///
    /// `PopupManager` knows which surfaces are tracked popups;
    /// [`find_popup_root_surface`] walks the popup's parent chain to the
    /// toplevel the window was built from. A popup whose first commit is the
    /// one that tracks it is already in the tracker here, because the commit
    /// handler above runs it first.
    fn refresh_popup_owner(&mut self, surface: &WlSurface) {
        let Some(popup) = self.popups.find_popup(surface) else {
            return;
        };
        let Ok(root) = find_popup_root_surface(&popup) else {
            return;
        };
        self.refresh_window_at_root(&root);
    }

    /// Recompute the record of the window built from `root`.
    ///
    /// Sources and metadata only: a popup mapping or leaving changes what the
    /// catalog says, not what the client committed, so no frame is offered. The
    /// layer bit follows the composed record, which is also how a window returns
    /// to the layer path when its last popup closes.
    fn refresh_window_at_root(&mut self, root: &WlSurface) {
        let Some(window) = self
            .space
            .elements()
            .find(|window| shows_surface(window, root))
            .cloned()
        else {
            return;
        };
        self.publish_sources_only(&window);
    }
}

/// The root surface of the toplevel `surface`'s popup belongs to.
///
/// Read from the popup's own role data rather than the tracker, so it still
/// answers while the surface is being destroyed — [`find_popup_root_surface`]
/// takes a tracked [`PopupKind`] and the tracker drops dead surfaces in
/// `cleanup`.
fn popup_root_surface(surface: &WlSurface) -> Option<WlSurface> {
    use smithay::wayland::shell::xdg::XdgPopupSurfaceData;

    let parent_of = |surface: &WlSurface| {
        with_states(surface, |states| {
            states
                .data_map
                .get::<XdgPopupSurfaceData>()
                .and_then(|data| data.lock().ok())
                .and_then(|attributes| attributes.parent.clone())
        })
    };

    let mut parent = parent_of(surface)?;
    while smithay::wayland::compositor::get_role(&parent) == Some(XDG_POPUP_ROLE) {
        parent = parent_of(&parent)?;
    }
    Some(parent)
}

// ===========================================================================
// Delegate macros
// ===========================================================================

smithay::delegate_compositor!(NescopeState);
smithay::delegate_dmabuf!(NescopeState);
smithay::delegate_shm!(NescopeState);
smithay::delegate_xdg_shell!(NescopeState);
smithay::delegate_seat!(NescopeState);
smithay::delegate_data_device!(NescopeState);
smithay::delegate_output!(NescopeState);
smithay::delegate_relative_pointer!(NescopeState);
smithay::delegate_pointer_constraints!(NescopeState);
smithay::delegate_xwayland_shell!(NescopeState);
smithay::delegate_viewporter!(NescopeState);
smithay::delegate_presentation!(NescopeState);
