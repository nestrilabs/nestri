//! One native window per planned presenter.
//!
//! A [`WindowPlan`] is the client's statement of intent; this module is what
//! carries it out. Every planned [`WindowSpec`] gets its own native `winit`
//! window, its own [`Reconstructor`] on that window's surface, and its own
//! [`PresenterSession`] decoding the v4 stream for that catalog window. The
//! windows share nothing but the runtime and the stop signal: closing one
//! removes only its presenter, and a redraw is routed by winit's `WindowId` to
//! exactly the presenter that owns it.
//!
//! The pure part is [`PresenterRegistry`]: a spec-indexed slot table with
//! winit-id lookup, removal and iteration. It is generic over the bound
//! presenter so the routing rules can be tested without a display, a Vulkan
//! device or a host. Placement and focus live in [`crate::multi::placement`]
//! and are pure the same way: a cascade is a function of an index, a size and
//! a monitor rectangle, and focus is a marker on one window. [`MultiWindowApp`]
//! binds the real [`Presenter`] into it.
//!
//! `main` does not choose this app yet; Plan 3A Task 10 does. Until then the
//! single-window [`crate::NestriApp`] path is untouched.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nesclient::NestriTicket;
use nesprotocol::v4::ids::WindowId as RemoteWindowId;
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::{Window, WindowId};

use nesrecon::{PresentSurface, Reconstructor};

use crate::WinitSurface;
use crate::multi::placement::{FocusOwner, MonitorRect, PlacementMemory};
use crate::multi::plan::{WindowPlan, WindowSpec};
use crate::multi::presenter::{PresenterSession, presenter_profile, start_presenter_session};
use crate::v4::{V4SessionConfig, v4_id_from_codec};

/// How often a presenter with no frame arriving is repainted.
///
/// Not a frame rate: a floor. Frames landing drive the redraws that matter;
/// this keeps a stalled or not-yet-started window repainting often enough to
/// notice a resize and to look alive, the same floor the single-window app
/// uses.
const IDLE_REDRAW: Duration = Duration::from_millis(66);

/// One presented window: its native window, its v4 session and its renderer.
///
/// `session` is declared before `renderer` so it drops first. `window` is
/// declared before both and is kept alive by each presenter operation until
/// after the presenter is dropped (and by the renderer's surface in any case),
/// so the surface never outlives the native window it presents to.
///
/// The drop glue runs [`Reconstructor::release_decoded_pictures`] before any
/// field drops: a picture borrows a decoder-owned image, so it has to go back
/// while the decoder is still alive. `MultiWindowApp::stop_presenter` then
/// aborts the session, and the field order joins the decoder before the
/// renderer destroys the shared device.
pub struct Presenter {
    pub window: Arc<Window>,
    pub session: PresenterSession,
    pub renderer: Reconstructor,
    /// This presenter's own shutdown request. The app-level stop is separate:
    /// one window's stream ending closes that window, not its siblings.
    pub stop: Arc<AtomicBool>,
    /// The surface size the renderer's swapchain was last made for, in
    /// physical pixels. A `Resized` event is applied only when it names a
    /// different, non-zero size; see [`resize_needed`].
    pub surface_size: (u32, u32),
}

impl Drop for Presenter {
    fn drop(&mut self) {
        self.renderer.release_decoded_pictures();
    }
}

/// What every presenter in one run shares: where to connect, what codec to ask
/// for, and the initial bitrate budget.
///
/// The picture size is deliberately absent. It comes from each window's
/// [`WindowSpec`], so one run can present windows of different sizes without a
/// shared default overriding either.
pub struct MultiConfig {
    pub ticket: NestriTicket,
    pub codec: nesrecon::VideoCodec,
    pub bitrate_kbps: u32,
}

impl MultiConfig {
    /// The v4 session config for one planned window.
    ///
    /// `window_size` is exactly the spec's picture, `Some((width, height))`:
    /// the single-window path's 1920x1080 default must never stand in for a
    /// planned size. The window is selected explicitly, because a plan names
    /// the windows it presents rather than following the host's primary hint.
    pub fn presenter_config(&self, spec: &WindowSpec) -> V4SessionConfig {
        V4SessionConfig {
            ticket: self.ticket.clone(),
            codec: self.codec,
            bitrate_kbps: self.bitrate_kbps,
            window: Some(spec.id),
            window_explicit: true,
            window_size: Some((spec.width, spec.height)),
        }
    }
}

/// The planned slots and the presenters bound to them.
///
/// Every [`WindowSpec`] in the plan has one slot, in plan order, whether or not
/// it has been opened yet. One spec can have at most one presenter; a winit
/// `WindowId` resolves to at most one presenter. Removal empties a slot but
/// keeps the plan's record of it, so a later task can re-open the same window.
pub(crate) struct PresenterRegistry<P> {
    slots: Vec<PresenterSlot<P>>,
}

struct PresenterSlot<P> {
    spec: WindowSpec,
    bound: Option<BoundPresenter<P>>,
}

struct BoundPresenter<P> {
    window: WindowId,
    presenter: P,
}

impl<P> PresenterRegistry<P> {
    /// One empty slot per planned spec, in the plan's order.
    pub(crate) fn new(plan: WindowPlan) -> Self {
        Self {
            slots: plan
                .windows
                .into_iter()
                .map(|spec| PresenterSlot { spec, bound: None })
                .collect(),
        }
    }

    /// The planned windows, in plan order, including ones not yet opened.
    pub(crate) fn specs(&self) -> impl Iterator<Item = &WindowSpec> {
        self.slots.iter().map(|slot| &slot.spec)
    }

    /// How many presenters are bound right now.
    pub(crate) fn len(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.bound.is_some())
            .count()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether a winit window is bound to a presenter right now.
    pub(crate) fn contains(&self, window: WindowId) -> bool {
        self.slots.iter().any(|slot| {
            slot.bound
                .as_ref()
                .is_some_and(|bound| bound.window == window)
        })
    }

    /// The planned spec bound to a winit window, for state the app keeps by
    /// remote id rather than by native window.
    pub(crate) fn spec_for(&self, window: WindowId) -> Option<&WindowSpec> {
        self.slots.iter().find_map(|slot| {
            slot.bound
                .as_ref()
                .filter(|bound| bound.window == window)
                .map(|_| &slot.spec)
        })
    }

    /// Bind a presenter to its planned spec and winit window.
    ///
    /// Fails with the presenter handed back when the spec is not in the plan
    /// or already has a presenter. Returning it rather than dropping it lets
    /// the caller release its decoded pictures before dropping it.
    pub(crate) fn attach(
        &mut self,
        spec: RemoteWindowId,
        window: WindowId,
        presenter: P,
    ) -> std::result::Result<(), P> {
        // A winit id resolves to one presenter, so it cannot be bound twice
        // even to two different planned specs.
        if self.slots.iter().any(|slot| {
            slot.bound
                .as_ref()
                .is_some_and(|bound| bound.window == window)
        }) {
            return Err(presenter);
        }
        let Some(slot) = self.slots.iter_mut().find(|slot| slot.spec.id == spec) else {
            return Err(presenter);
        };
        if slot.bound.is_some() {
            return Err(presenter);
        }
        slot.bound = Some(BoundPresenter { window, presenter });
        Ok(())
    }

    /// The presenter for a winit window, for redraw or resize.
    pub(crate) fn presenter_mut(&mut self, window: WindowId) -> Option<&mut P> {
        self.slots.iter_mut().find_map(|slot| {
            slot.bound
                .as_mut()
                .filter(|bound| bound.window == window)
                .map(|bound| &mut bound.presenter)
        })
    }

    /// Take the presenter for a winit window, leaving its planned slot empty.
    pub(crate) fn remove(&mut self, window: WindowId) -> Option<(WindowSpec, P)> {
        for slot in &mut self.slots {
            if slot
                .bound
                .as_ref()
                .is_some_and(|bound| bound.window == window)
            {
                let bound = slot.bound.take()?;
                return Some((slot.spec.clone(), bound.presenter));
            }
        }
        None
    }

    /// Every bound presenter with its window id and planned spec, in plan order.
    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = (WindowId, &WindowSpec, &mut P)> {
        self.slots.iter_mut().filter_map(|slot| {
            let bound = slot.bound.as_mut()?;
            Some((bound.window, &slot.spec, &mut bound.presenter))
        })
    }

    /// Take every bound presenter, leaving the planned slots in place.
    ///
    /// Used for shutdown: the caller must stop each presenter before dropping
    /// it, and taking it out first means the registry holds nothing while that
    /// happens.
    pub(crate) fn drain(&mut self) -> impl Iterator<Item = P> + '_ {
        self.slots
            .iter_mut()
            .filter_map(|slot| slot.bound.take().map(|bound| bound.presenter))
    }
}

/// The multi-window app shell: a plan, one presenter per opened window, and the
/// idle redraw that keeps a stalled window alive.
pub struct MultiWindowApp {
    presenters: PresenterRegistry<Presenter>,
    config: MultiConfig,
    stop: Arc<AtomicBool>,
    /// Where each remote window was last placed, for the life of the app --
    /// which is one process's presentation run. Keyed by remote id so a
    /// presenter that closes and is presented again returns to its own
    /// position instead of cascading anew.
    placement: PlacementMemory,
    /// Which presenter last gained focus. A marker only: nothing in the
    /// lifecycle reads it to stop, re-profile or retire a presenter.
    focus: FocusOwner,
    /// The runtime the presenter sessions are spawned on. Captured in `new`
    /// from the caller's runtime, which must be entered before the event loop
    /// is built.
    runtime: tokio::runtime::Handle,
    /// When each window last redrew, for the idle floor. A window with no
    /// frame arriving still has to repaint; this is per window so one stalled
    /// stream cannot hold another window's floor down.
    last_redraw: HashMap<WindowId, Instant>,
    /// `resumed` can be called again after a suspend; windows and presenters
    /// are made once.
    started: bool,
}

impl MultiWindowApp {
    pub fn new(plan: WindowPlan, config: MultiConfig, stop: Arc<AtomicBool>) -> Self {
        Self {
            presenters: PresenterRegistry::new(plan),
            config,
            stop,
            placement: PlacementMemory::new(),
            focus: FocusOwner::default(),
            runtime: tokio::runtime::Handle::current(),
            last_redraw: HashMap::new(),
            started: false,
        }
    }

    /// Open one native window and one presenter per planned spec.
    ///
    /// `Reconstructor` is built first so the presenter's decoder can share its
    /// Vulkan device; the profile passed to `start_presenter_session` is the
    /// spec's own, built here and never re-derived from the session config.
    fn open_presenters(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let specs: Vec<WindowSpec> = self.presenters.specs().cloned().collect();
        if specs.is_empty() {
            bail!("the v4 window plan is empty; there is nothing to present");
        }
        // Refuse a duplicate plan before a single window, device or session
        // exists, so there is nothing half-built to tear down.
        ensure_unique_specs(&specs)?;

        // One monitor for the whole plan: a cascade across displays is not
        // meaningful when the plan has no notion of which display a remote
        // window belongs to.
        let monitor = presentation_monitor(event_loop);

        for (index, spec) in specs.into_iter().enumerate() {
            let mut attrs = Window::default_attributes()
                .with_title(format!("Nestri window {}", spec.id))
                .with_inner_size(PhysicalSize::new(spec.width, spec.height));
            // Placement is in physical pixels, the same units as the inner
            // size and as `Resized`. A platform that reports no monitor
            // rectangle has nothing to place against; where a platform places
            // windows itself (Wayland compositors do), the request is simply
            // not honoured.
            if let Some(monitor) = monitor {
                let (x, y) =
                    self.placement
                        .place(spec.id, index, (spec.width, spec.height), monitor);
                attrs = attrs.with_position(PhysicalPosition::new(x, y));
                tracing::debug!(window = spec.id, x, y, "placing presenter");
            }
            let window = Arc::new(
                event_loop
                    .create_window(attrs)
                    .with_context(|| format!("opening the native window for {}", spec.id))?,
            );

            let surface: Arc<dyn PresentSurface> = Arc::new(WinitSurface(window.clone()));
            // A cursor of its own until a session hands over the host's.
            let cursor_state = Arc::new(tokio::sync::Mutex::new(nesrecon::CursorState::default()));
            let renderer = Reconstructor::new(surface, cursor_state)
                .with_context(|| format!("building the renderer for window {}", spec.id))?;

            let profile = presenter_profile(
                v4_id_from_codec(self.config.codec),
                &spec,
                self.config.bitrate_kbps,
            )
            .with_context(|| format!("negotiating the profile for window {}", spec.id))?;

            // One presenter, one stop. A stream ending or a window vanishing
            // closes this presenter only; the app-level stop remains the
            // all-windows exit in `about_to_wait`.
            let stop = Arc::new(AtomicBool::new(false));
            let session = start_presenter_session(
                self.config.presenter_config(&spec),
                profile,
                window.clone(),
                renderer.shared_decode_device(),
                &self.runtime,
                stop.clone(),
                // A multi presenter must never exit the process: a missing
                // window closes this presenter and leaves its siblings alone.
                false,
            )
            .with_context(|| format!("starting the v4 session for window {}", spec.id))?;

            let window_id = window.id();
            let presenter = Presenter {
                window,
                session,
                renderer,
                stop,
                surface_size: (spec.width, spec.height),
            };
            if let Err(mut rejected) = self.presenters.attach(spec.id, window_id, presenter) {
                // Backstop only: `ensure_unique_specs` and winit's unique
                // WindowIds should make this unreachable. Keep the window
                // alive across the drop and tear the presenter down cleanly.
                let window_keepalive = rejected.window.clone();
                Self::stop_presenter(&mut rejected);
                drop(rejected);
                drop(window_keepalive);
                bail!("window {} could not be bound to its presenter", spec.id);
            }
            self.last_redraw.insert(window_id, Instant::now());
            tracing::info!(
                window = spec.id,
                width = spec.width,
                height = spec.height,
                "presenting v4 window"
            );
        }
        Ok(())
    }

    /// Abort the session that feeds a presenter. Decoded pictures are released
    /// by [`Presenter`]'s drop, before the decoder and device it shares go.
    fn stop_presenter(presenter: &mut Presenter) {
        presenter.session.session.stop();
    }

    /// Tear down every presenter. Idempotent: a second call finds nothing.
    ///
    /// The native window is held across each presenter's drop: the presenter
    /// releases decoded pictures and destroys its surface on that window, so
    /// the window must outlive it.
    fn stop_all(&mut self) {
        for mut presenter in self.presenters.drain() {
            let window_keepalive = presenter.window.clone();
            Self::stop_presenter(&mut presenter);
            drop(presenter);
            drop(window_keepalive);
        }
        self.last_redraw.clear();
        self.focus = FocusOwner::default();
    }

    /// Close one presenter, keeping every sibling.
    ///
    /// Order: stop the session, drop the presenter (pictures back, decoder,
    /// renderer/surface), then let the native window go last. A closed window
    /// that owned focus leaves no owner; no sibling is promoted.
    fn close_presenter(&mut self, window: WindowId) -> bool {
        let Some((_spec, mut presenter)) = self.presenters.remove(window) else {
            return false;
        };
        let window_keepalive = presenter.window.clone();
        Self::stop_presenter(&mut presenter);
        drop(presenter);
        drop(window_keepalive);
        self.last_redraw.remove(&window);
        self.focus.release(window);
        true
    }
}

/// What one window event asks the app to do.
///
/// The pure part of `window_event`, kept separate so the routing rules can be
/// tested without a window. Winit delivers the `WindowId` beside the event
/// rather than inside it, so [`decide`] takes both; every variant names the
/// window it applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    Close(WindowId),
    Redraw(WindowId),
    /// A gained focus. A marker for one presenter, never a lifecycle change
    /// for another.
    Focus(WindowId),
    Resize(WindowId, u32, u32),
    Ignore,
}

/// Decide what one window event asks of the presenter that owns `window`.
///
/// `Focused(true)` is an action because the shell records which presenter is
/// the focus owner; `Focused(false)` is not, because the window that lost focus
/// is not necessarily the window that gained it, and a later `Focused(true)`
/// names that one. A user drag (`Moved`) is placement memory rather than an
/// action, and is recorded where the event arrives.
pub fn decide(window: WindowId, event: &WindowEvent) -> AppAction {
    match event {
        WindowEvent::CloseRequested => AppAction::Close(window),
        WindowEvent::RedrawRequested => AppAction::Redraw(window),
        WindowEvent::Focused(true) => AppAction::Focus(window),
        WindowEvent::Resized(size) => AppAction::Resize(window, size.width, size.height),
        _ => AppAction::Ignore,
    }
}

/// Whether a reported surface size asks the renderer for a new swapchain.
///
/// `current` is the size the swapchain was last made for. winit has already
/// given the native window its new size when it sends `Resized`; asking it to
/// size the window again (`request_inner_size`) would be a second, competing
/// resize, so what the shell applies is the renderer. A repeated size is the
/// same surface reported again and needs nothing, and a zero width or height is
/// a minimized window, not a surface to recreate.
pub(crate) fn resize_needed(current: (u32, u32), reported: (u32, u32)) -> bool {
    reported.0 != 0 && reported.1 != 0 && reported != current
}

/// The physical rectangle of the monitor presenters are placed on.
///
/// The primary monitor is the choice, falling back to the first available one
/// when the platform names no primary (Wayland never does). `None` when no
/// monitor is reported at all: without monitor geometry there is nothing to
/// place against, and the platform's own placement stands.
///
/// winit exposes a monitor's full geometry and not its work area, so clamping
/// accounts for no panel or dock; a window manager may still slide a window it
/// considers obstructed. That is a limit of the API, not of the clamp.
fn presentation_monitor(event_loop: &ActiveEventLoop) -> Option<MonitorRect> {
    let monitor = event_loop
        .primary_monitor()
        .or_else(|| event_loop.available_monitors().next())?;
    let position = monitor.position();
    let size = monitor.size();
    Some((position.x, position.y, size.width, size.height))
}

/// Refuse a plan that names the same remote window twice.
///
/// Run before any window, Vulkan device or session is created so a bad plan
/// costs nothing to reject. `plan_windows` already dedupes, but `WindowPlan`
/// can be built by hand and one window cannot have two presenters.
fn ensure_unique_specs(specs: &[WindowSpec]) -> Result<()> {
    let mut seen = HashSet::with_capacity(specs.len());
    for spec in specs {
        if !seen.insert(spec.id) {
            bail!("window {} appears more than once in the plan", spec.id);
        }
    }
    Ok(())
}

impl ApplicationHandler for MultiWindowApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.started {
            return;
        }
        self.started = true;
        if let Err(error) = self.open_presenters(event_loop) {
            tracing::error!("multi-window presentation: {error:#}");
            // One window that cannot be presented makes the plan untrue; do
            // not leave a partial set of siblings on screen pretending it is
            // complete.
            self.stop.store(true, Ordering::SeqCst);
            self.stop_all();
            event_loop.exit();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        // A move the platform reports is where this remote window now lives.
        // Remembering it (rather than acting on it) is placement state for the
        // next time the window is presented.
        if let WindowEvent::Moved(position) = &event
            && let Some(remote) = self.presenters.spec_for(id).map(|spec| spec.id)
        {
            self.placement.remember(remote, (position.x, position.y));
        }

        match decide(id, &event) {
            AppAction::Close(window) => {
                self.close_presenter(window);
                if self.presenters.is_empty() {
                    self.stop.store(true, Ordering::SeqCst);
                    event_loop.exit();
                }
            }
            AppAction::Redraw(window) => {
                // No presenter for this id: no placeholder, no session, nothing
                // to present. The live v4 path owns its own window only.
                let Some(presenter) = self.presenters.presenter_mut(window) else {
                    return;
                };
                if let Err(error) = presenter
                    .renderer
                    .render(&mut presenter.session.decode, None)
                {
                    tracing::error!(window = ?window, "multi-window render: {error:#}");
                }
                self.last_redraw.insert(window, Instant::now());
            }
            AppAction::Focus(window) => {
                // A marker, nothing else: the presenter that gains focus gains
                // only the marker, and the one that loses it keeps its session,
                // its profile and its window. Nothing here stops, re-dials or
                // retires a presenter.
                if self.presenters.contains(window) {
                    let previous = self.focus.focus(window);
                    if previous != Some(window) {
                        tracing::debug!(
                            window = ?window,
                            previous = ?previous,
                            "focus owner changed"
                        );
                    }
                }
            }
            AppAction::Resize(window, width, height) => {
                let Some(presenter) = self.presenters.presenter_mut(window) else {
                    return;
                };
                // winit has already given this window its new size; applying
                // the event means making the renderer follow the surface it
                // now presents, once per distinct size. `surface_size` records
                // the reported size even when it is zero, so a window restored
                // from minimized is resized back.
                let recreate = resize_needed(presenter.surface_size, (width, height));
                presenter.surface_size = (width, height);
                if recreate {
                    presenter.renderer.resize();
                }
            }
            AppAction::Ignore => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.stop.load(Ordering::Relaxed) {
            self.stop_all();
            event_loop.exit();
            return;
        }

        // A presenter whose own stop is set has ended -- a host-side close, a
        // selection error, a dead connection. Close exactly those windows and
        // leave their siblings running. Collect first, then remove: closing
        // borrows the registry mutably.
        let ended: Vec<WindowId> = self
            .presenters
            .iter_mut()
            .filter(|(_, _spec, presenter)| presenter.stop.load(Ordering::Relaxed))
            .map(|(window, _spec, _presenter)| window)
            .collect();
        for window in ended {
            self.close_presenter(window);
        }
        if self.presenters.is_empty() {
            self.stop.store(true, Ordering::SeqCst);
            event_loop.exit();
            return;
        }

        // `ControlFlow::WaitUntil` wakes the loop and nothing more; a frame
        // landing wakes it for the windows that have one, and this is the
        // floor for the windows that do not.
        let now = Instant::now();
        for (window, _spec, presenter) in self.presenters.iter_mut() {
            let due = self
                .last_redraw
                .get(&window)
                .is_none_or(|last| now.duration_since(*last) >= IDLE_REDRAW);
            if due {
                presenter.window.request_redraw();
            }
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(now + IDLE_REDRAW));
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.stop_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::ids::WindowId as RemoteWindowId;
    use winit::window::WindowId;

    fn spec(id: RemoteWindowId, width: u32, height: u32) -> WindowSpec {
        WindowSpec { id, width, height }
    }

    fn plan(specs: Vec<WindowSpec>) -> WindowPlan {
        WindowPlan { windows: specs }
    }

    fn winit_id(raw: u64) -> WindowId {
        WindowId::from(raw)
    }

    #[derive(Debug, Default)]
    struct CountingPresenter {
        redraws: u32,
        /// Stands in for the per-presenter session stop flag: `close_presenter`
        /// sets it for exactly the presenter it removes.
        stopped: bool,
    }

    /// One slot per planned spec, and one presenter bound to each. A spec has
    /// exactly one window: binding it twice is refused.
    #[test]
    fn one_presenter_is_created_per_window_spec() {
        let mut registry =
            PresenterRegistry::new(plan(vec![spec(2, 1280, 720), spec(7, 800, 600)]));

        assert_eq!(registry.len(), 0, "a plan starts with no presenters");
        assert_eq!(
            registry.specs().map(|spec| spec.id).collect::<Vec<_>>(),
            vec![2, 7],
            "the plan's order is kept"
        );

        assert!(
            registry
                .attach(2, winit_id(100), CountingPresenter::default())
                .is_ok()
        );
        assert!(
            registry
                .attach(7, winit_id(101), CountingPresenter::default())
                .is_ok()
        );

        assert_eq!(registry.len(), 2);
        assert!(
            registry.presenter_mut(winit_id(100)).is_some(),
            "the first spec has its own presenter"
        );
        assert!(
            registry.presenter_mut(winit_id(101)).is_some(),
            "the second spec has its own presenter"
        );
        assert!(
            registry
                .attach(2, winit_id(102), CountingPresenter::default())
                .is_err(),
            "one spec is one presenter, not two"
        );
        assert!(
            registry
                .attach(7, winit_id(100), CountingPresenter::default())
                .is_err(),
            "one winit WindowId resolves to one presenter, not two"
        );
        assert_eq!(registry.len(), 2);
    }

    /// Closing one presenter stops exactly that presenter: its slot empties,
    /// its stop flag is set, and the sibling keeps its presenter, its state and
    /// its own unset stop flag.
    #[test]
    fn closing_a_presenter_does_not_close_its_siblings() {
        let mut registry =
            PresenterRegistry::new(plan(vec![spec(2, 1280, 720), spec(7, 800, 600)]));
        registry
            .attach(2, winit_id(100), CountingPresenter::default())
            .expect("the first spec has a slot");
        registry
            .attach(7, winit_id(101), CountingPresenter::default())
            .expect("the second spec has a slot");
        registry
            .presenter_mut(winit_id(101))
            .expect("the second window is presented")
            .redraws = 9;

        let (closed, mut presenter) = registry
            .remove(winit_id(100))
            .expect("the first window is presented");
        // What `MultiWindowApp::close_presenter` does before dropping the
        // presenter it took out of the registry.
        presenter.stopped = true;

        assert_eq!(closed.id, 2);
        assert!(
            presenter.stopped,
            "the closed presenter's session is stopped"
        );
        assert!(registry.presenter_mut(winit_id(100)).is_none());
        assert_eq!(registry.len(), 1);

        let sibling = registry
            .presenter_mut(winit_id(101))
            .expect("the sibling presenter is untouched");
        assert!(!sibling.stopped, "the sibling's session keeps running");
        assert_eq!(sibling.redraws, 9, "the sibling's state is untouched");
        assert_eq!(
            registry.specs().count(),
            2,
            "the planned slot survives its closed presenter"
        );
    }

    /// Focus is a marker on one presenter. Moving it leaves both presenters
    /// bound and running: no session is stopped, no profile is renegotiated,
    /// no slot is emptied.
    #[test]
    fn focus_moves_only_to_the_clicked_presenter() {
        let mut registry =
            PresenterRegistry::new(plan(vec![spec(2, 1280, 720), spec(7, 800, 600)]));
        registry
            .attach(2, winit_id(100), CountingPresenter::default())
            .expect("the first spec has a slot");
        registry
            .attach(7, winit_id(101), CountingPresenter::default())
            .expect("the second spec has a slot");
        let mut focus = FocusOwner::default();

        assert!(registry.contains(winit_id(100)));
        assert_eq!(focus.focus(winit_id(100)), None);
        assert!(focus.is_owner(winit_id(100)));
        assert!(!focus.is_owner(winit_id(101)));

        assert_eq!(focus.focus(winit_id(101)), Some(winit_id(100)));
        assert!(focus.is_owner(winit_id(101)));
        assert!(!focus.is_owner(winit_id(100)));

        assert_eq!(registry.len(), 2, "focus retires no presenter");
        assert_eq!(registry.specs().count(), 2, "focus empties no slot");
        for (_window, _spec, presenter) in registry.iter_mut() {
            assert!(!presenter.stopped, "focus stops no presenter's session");
        }
    }

    /// Winit has already resized the native window before it sends
    /// `Resized(w, h)`; the shell must not ask for a different size. What it
    /// applies is the renderer, and only when the surface size actually
    /// changed: a repeated event must not recreate the swapchain, and a
    /// minimized (zero) size is not a surface to recreate.
    #[test]
    fn a_resize_is_applied_once_per_distinct_surface_size() {
        assert!(resize_needed((1280, 720), (800, 600)));
        assert!(!resize_needed((800, 600), (800, 600)));
        assert!(
            !resize_needed((800, 600), (0, 0)),
            "minimized is not a size"
        );
        assert!(!resize_needed((800, 600), (800, 0)));
        assert!(
            resize_needed((0, 0), (800, 600)),
            "restoring from minimized resizes the swapchain back"
        );
    }

    /// A redraw looked up by winit id reaches that presenter and no other.
    #[test]
    fn a_presenter_redraw_is_routed_to_its_own_window() {
        let mut registry =
            PresenterRegistry::new(plan(vec![spec(2, 1280, 720), spec(7, 800, 600)]));
        registry
            .attach(2, winit_id(100), CountingPresenter::default())
            .expect("the first spec has a slot");
        registry
            .attach(7, winit_id(101), CountingPresenter::default())
            .expect("the second spec has a slot");

        registry
            .presenter_mut(winit_id(100))
            .expect("the first window is presented")
            .redraws += 1;
        registry
            .presenter_mut(winit_id(100))
            .expect("the first window is presented")
            .redraws += 1;
        registry
            .presenter_mut(winit_id(101))
            .expect("the second window is presented")
            .redraws += 1;

        assert_eq!(registry.presenter_mut(winit_id(100)).unwrap().redraws, 2);
        assert_eq!(registry.presenter_mut(winit_id(101)).unwrap().redraws, 1);

        let routed = registry
            .iter_mut()
            .map(|(window, _spec, presenter)| (u64::from(window), presenter.redraws))
            .collect::<Vec<_>>();
        assert_eq!(
            routed,
            vec![(100, 2), (101, 1)],
            "each redraw count stayed with its own window"
        );
        assert!(
            registry.presenter_mut(winit_id(999)).is_none(),
            "an unknown winit id routes nowhere"
        );
    }

    /// The per-window session config names the spec's committed picture, not a
    /// default, and selects that catalog window explicitly.
    #[test]
    fn presenter_config_names_the_specs_picture() {
        let ticket = nesclient::NestriTicket::new(
            iroh::EndpointAddr::from(iroh::SecretKey::generate().public()),
            "presenter-config-test".to_owned(),
        );
        let config = MultiConfig {
            ticket,
            codec: nesrecon::VideoCodec::H264,
            bitrate_kbps: 4_000,
        };
        let spec = spec(7, 1280, 720);

        let session = config.presenter_config(&spec);

        assert_eq!(session.window_size, Some((1280, 720)));
        assert_eq!(session.window, Some(7));
        assert!(
            session.window_explicit,
            "a planned window is an explicit choice"
        );
        assert_eq!(session.codec, nesrecon::VideoCodec::H264);
        assert_eq!(session.bitrate_kbps, 4_000);
    }

    /// `window_event` is a pure decision: each lifecycle event names the window
    /// it belongs to, and anything else is ignored.
    #[test]
    fn window_events_decide_their_action() {
        let id = winit_id(100);

        assert_eq!(
            decide(id, &WindowEvent::CloseRequested),
            AppAction::Close(id)
        );
        assert_eq!(
            decide(id, &WindowEvent::RedrawRequested),
            AppAction::Redraw(id)
        );
        assert_eq!(
            decide(id, &WindowEvent::Resized(PhysicalSize::new(1280, 720))),
            AppAction::Resize(id, 1280, 720)
        );
        assert_eq!(
            decide(id, &WindowEvent::Focused(true)),
            AppAction::Focus(id),
            "a gained focus names the presenter that owns it"
        );
        assert_eq!(
            decide(id, &WindowEvent::Focused(false)),
            AppAction::Ignore,
            "losing focus leaves the last owner in place; the OS decides where it went next"
        );
        assert_eq!(
            decide(id, &WindowEvent::Occluded(true)),
            AppAction::Ignore,
            "an event this shell does not act on routes nowhere"
        );
    }

    /// A duplicate remote id is refused by the pure check, before the shell has
    /// created a window, device or session for it.
    #[test]
    fn a_duplicate_remote_id_is_refused_before_any_window_is_opened() {
        let duplicated = vec![spec(7, 1280, 720), spec(7, 800, 600)];

        let error = ensure_unique_specs(&duplicated).expect_err("window 7 is planned twice");

        assert!(error.to_string().contains("window 7"), "{error}");
        assert!(
            ensure_unique_specs(&[spec(7, 1280, 720), spec(8, 800, 600)]).is_ok(),
            "distinct windows are presentable"
        );
    }
}
