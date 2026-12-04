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
//! device or a host. [`MultiWindowApp::apply_catalog`] uses those helpers to
//! keep the planned slots in step with the host's follow-up catalog messages,
//! returning [`AppAction`] intent rather than creating windows itself.
//! Placement and focus live in [`crate::multi::placement`] and are pure the
//! same way: a cascade is a function of an index, a size and a monitor
//! rectangle, and focus is a marker on one window. [`MultiWindowApp`] binds the
//! real [`Presenter`] into it.
//!
//! `main` does not choose this app yet; Plan 3A Task 10 does. Until then the
//! single-window [`crate::NestriApp`] path is untouched.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nesclient::NestriTicket;
use nesprotocol::v4::control::WindowInfo;
use nesprotocol::v4::ids::WindowId as RemoteWindowId;
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::{Window, WindowId};

use nesrecon::{PresentSurface, Reconstructor};

use crate::WinitSurface;
use crate::multi::catalog::CatalogUpdate;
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

/// Which catalog windows this run is willing to present.
///
/// The initial [`WindowPlan`] is already the user's selection; this mode governs
/// the windows the catalog opens *after* that plan, so one run can either
/// follow the whole catalog or stay with the ids it named. The mode never
/// changes what an already planned window does: a `Changed` or `Closed` for a
/// planned window is handled whether or not a later open would be admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogMode {
    /// Admit every window the host opens.
    All,
    /// Admit only these ids; every other open is ignored.
    Only(HashSet<RemoteWindowId>),
}

impl CatalogMode {
    /// Whether a catalog window newly opened by the host belongs in this run.
    pub fn admits(&self, window: RemoteWindowId) -> bool {
        match self {
            Self::All => true,
            Self::Only(selected) => selected.contains(&window),
        }
    }
}

/// The planned slots and the presenters bound to them.
///
/// Every [`WindowSpec`] in the plan has one slot, in plan order, whether or not
/// it has been opened yet. One spec can have at most one presenter; a winit
/// `WindowId` resolves to at most one presenter. A user close empties a slot
/// but keeps the plan's record of it; a catalog close removes the slot
/// outright, because the window no longer exists to be presented again.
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

    /// The native window bound to a remote window right now, if any.
    ///
    /// This is the catalog route's bridge from a remote id to the winit id it
    /// has to close; an appended spec has no window until it is attached.
    pub(crate) fn window_for(&self, spec: RemoteWindowId) -> Option<WindowId> {
        self.slots
            .iter()
            .find(|slot| slot.spec.id == spec)
            .and_then(|slot| slot.bound.as_ref().map(|bound| bound.window))
    }

    /// Whether the plan already has a slot for a remote window.
    pub(crate) fn has_spec(&self, spec: RemoteWindowId) -> bool {
        self.slots.iter().any(|slot| slot.spec.id == spec)
    }

    /// Append one empty planned slot for a window the catalog opened.
    ///
    /// Returns `false` when the id is already planned: one window has one
    /// presenter, and a replayed `Opened` must not append a second slot.
    pub(crate) fn add_spec(&mut self, spec: WindowSpec) -> bool {
        if self.has_spec(spec.id) {
            return false;
        }
        self.slots.push(PresenterSlot { spec, bound: None });
        true
    }

    /// The planned spec for a remote window, for updating its picture in place.
    pub(crate) fn spec_mut(&mut self, spec: RemoteWindowId) -> Option<&mut WindowSpec> {
        self.slots
            .iter_mut()
            .find(|slot| slot.spec.id == spec)
            .map(|slot| &mut slot.spec)
    }

    /// Take a planned spec out of the registry, presenter included.
    ///
    /// Used when the catalog closes a window: the slot itself goes, unlike
    /// [`Self::remove`], which empties the slot and keeps the plan's record.
    /// The bound presenter is handed back rather than dropped so the caller can
    /// stop its session and release its decoded pictures first.
    #[allow(clippy::type_complexity)]
    pub(crate) fn remove_spec(
        &mut self,
        spec: RemoteWindowId,
    ) -> Option<(WindowSpec, Option<(WindowId, P)>)> {
        let index = self.slots.iter().position(|slot| slot.spec.id == spec)?;
        let slot = self.slots.remove(index);
        Some((
            slot.spec,
            slot.bound.map(|bound| (bound.window, bound.presenter)),
        ))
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
    /// Which later catalog opens are admitted. The initial plan is already
    /// selected; this only governs follow-up `Opened` messages.
    catalog: CatalogMode,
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
    /// `catalog` decides which windows the host opens later; the plan passed
    /// here is already the selection for the windows present at startup.
    pub fn new(
        plan: WindowPlan,
        config: MultiConfig,
        catalog: CatalogMode,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            presenters: PresenterRegistry::new(plan),
            config,
            catalog,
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

    /// Apply one catalog follow-up to the presenter set.
    ///
    /// The registry's specs are updated here and any presenter the catalog
    /// closed is stopped and dropped, but no native window can be created:
    /// this has no [`ActiveEventLoop`]. The returned actions are the intent a
    /// later handler applies with the event loop. In particular a `Changed`
    /// only updates the expected picture; the presenter's existing v4 session
    /// receives its own host `WindowChanged` and resubscribes itself, so this
    /// never re-dials or restarts a presenter.
    pub fn apply_catalog(&mut self, update: CatalogUpdate) -> Vec<AppAction> {
        let (actions, removed) = route_catalog(&mut self.presenters, &self.catalog, update);
        for (window, mut presenter) in removed {
            // The native window outlives the presenter: the renderer destroys
            // its surface on that window during the presenter's drop.
            let window_keepalive = presenter.window.clone();
            Self::stop_presenter(&mut presenter);
            drop(presenter);
            drop(window_keepalive);
            self.last_redraw.remove(&window);
            self.focus.release(window);
        }
        actions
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
///
/// The catalog variants are intent, not actions that `window_event` applies:
/// [`MultiWindowApp::apply_catalog`] returns them without a native window, and
/// the later event-loop handler creates or closes the winit window they name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    Close(WindowId),
    Redraw(WindowId),
    /// A gained focus. A marker for one presenter, never a lifecycle change
    /// for another.
    Focus(WindowId),
    Resize(WindowId, u32, u32),
    /// Open a native window and one presenter for a newly catalogued window.
    Open(WindowSpec),
    /// The catalog closed this remote window: remove its native window and
    /// presenter, leaving every sibling alone.
    CloseRemote(RemoteWindowId),
    /// The catalog changed this remote window's picture. The spec is updated;
    /// the existing presenter's session handles the resubscribe itself.
    Changed(RemoteWindowId, WindowSpec),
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

/// The picture a catalog entry names, or `None` when it has no picture.
///
/// The catalog's width and height are the committed picture and nothing else.
/// Zero is refused rather than replaced by a default: a presenter negotiated
/// at a guessed size would disagree with the window it claims to present.
fn spec_from_info(info: &WindowInfo) -> Option<WindowSpec> {
    if info.width == 0 || info.height == 0 {
        return None;
    }
    Some(WindowSpec {
        id: info.id,
        width: info.width,
        height: info.height,
    })
}

/// Apply one catalog update to the planned slots, returning intent.
///
/// Pure: it touches only the registry's specs and takes no display, Vulkan
/// device or v4 client, so every routing rule is testable with a fake
/// presenter. A closed window's bound presenter is handed back for the caller
/// to stop and drop; an opened or changed window is only recorded, because
/// creating a native window needs the event loop the caller owns.
///
/// `Opened` is admitted by `mode`; `Changed` and `Closed` act on whatever slot
/// the plan already has, so a window selected at startup keeps receiving its
/// changes regardless of how later opens are admitted. `Primary` never affects
/// presentation.
pub(crate) fn route_catalog<P>(
    registry: &mut PresenterRegistry<P>,
    mode: &CatalogMode,
    update: CatalogUpdate,
) -> (Vec<AppAction>, Vec<(WindowId, P)>) {
    match update {
        CatalogUpdate::Opened(info) => {
            if !mode.admits(info.id) {
                tracing::debug!(window = info.id, "catalog window not selected");
                return (Vec::new(), Vec::new());
            }
            let Some(spec) = spec_from_info(&info) else {
                tracing::warn!(
                    window = info.id,
                    "refusing a catalog window with no picture"
                );
                return (Vec::new(), Vec::new());
            };
            if !registry.add_spec(spec.clone()) {
                tracing::debug!(window = info.id, "catalog window is already planned");
                return (Vec::new(), Vec::new());
            }
            (vec![AppAction::Open(spec)], Vec::new())
        }
        CatalogUpdate::Changed(info) => {
            let Some(picture) = spec_from_info(&info) else {
                tracing::warn!(
                    window = info.id,
                    "refusing a catalog change with no picture"
                );
                return (Vec::new(), Vec::new());
            };
            let Some(spec) = registry.spec_mut(info.id) else {
                tracing::debug!(window = info.id, "catalog change for an unpresented window");
                return (Vec::new(), Vec::new());
            };
            // The slot keeps its position; only the committed picture moves.
            // The presenter already bound to this slot is untouched: its own
            // session receives the host's `WindowChanged` and resubscribes.
            spec.width = picture.width;
            spec.height = picture.height;
            let changed = spec.clone();
            (vec![AppAction::Changed(info.id, changed)], Vec::new())
        }
        CatalogUpdate::Closed(id) => {
            let native = registry.window_for(id);
            let Some((_spec, bound)) = registry.remove_spec(id) else {
                tracing::debug!(window = id, "catalog close for an unpresented window");
                return (Vec::new(), Vec::new());
            };
            tracing::debug!(window = id, native = ?native, "catalog closed a window");
            (
                vec![AppAction::CloseRemote(id)],
                bound.into_iter().collect(),
            )
        }
        CatalogUpdate::Primary(_) => (Vec::new(), Vec::new()),
    }
}

/// The presenters whose own stop flag is set: a connection that ended, a
/// selection error, a host-side close.
///
/// Selecting them is not closing them: `about_to_wait` closes exactly these
/// windows. One failed presenter never calls `stop_all`, so its siblings keep
/// their sessions.
pub(crate) fn presenters_to_close<P>(
    registry: &mut PresenterRegistry<P>,
    stopped: impl Fn(&P) -> bool,
) -> Vec<WindowId> {
    registry
        .iter_mut()
        .filter(|(_, _, presenter)| stopped(presenter))
        .map(|(window, _, _)| window)
        .collect()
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
            // Catalog intent is returned by `apply_catalog`, not by a window
            // event; `decide` cannot produce these. The later catalog handler
            // applies them with the event loop.
            AppAction::Open(_) | AppAction::CloseRemote(_) | AppAction::Changed(_, _) => {}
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
        // leave their siblings running; only an all-presenters stop exits.
        let ended = presenters_to_close(&mut self.presenters, |presenter| {
            presenter.stop.load(Ordering::Relaxed)
        });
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
    use nesprotocol::v4::control::{CaptureSources, WindowRole};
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

    fn catalog_info(id: RemoteWindowId, width: u32, height: u32) -> WindowInfo {
        WindowInfo {
            id,
            title: format!("window {id}"),
            app_id: None,
            role: WindowRole::Regular,
            width,
            height,
            focused: false,
            fullscreen: false,
            primary: false,
            sources: CaptureSources::COMPOSITOR,
            has_overlays: false,
        }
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

    /// A window the catalog opens under `--all` gets exactly one planned slot
    /// and an `Open` intent. The app records that intent; it cannot create a
    /// window here, so no presenter is bound until the event-loop handler runs.
    #[test]
    fn a_new_window_opens_one_presenter_when_all_is_selected() {
        let mut registry =
            PresenterRegistry::<CountingPresenter>::new(plan(vec![spec(2, 1280, 720)]));

        let (actions, removed) = route_catalog(
            &mut registry,
            &CatalogMode::All,
            CatalogUpdate::Opened(catalog_info(7, 1024, 768)),
        );

        assert_eq!(actions, vec![AppAction::Open(spec(7, 1024, 768))]);
        assert!(removed.is_empty(), "nothing is closed when a window opens");
        assert_eq!(
            registry.specs().map(|spec| spec.id).collect::<Vec<_>>(),
            vec![2, 7],
            "the new window is appended once, after the planned ones"
        );
        assert_eq!(
            registry.len(),
            0,
            "apply_catalog returns intent; it does not create a presenter"
        );
    }

    /// `All` admits any opened window; `Only` admits exactly the ids it names
    /// and ignores every other catalog open, without disturbing the plan.
    #[test]
    fn catalog_mode_selects_all_or_only_the_named_windows() {
        assert!(CatalogMode::All.admits(7));
        let only = CatalogMode::Only(HashSet::from([7]));
        assert!(only.admits(7));
        assert!(!only.admits(8), "an unnamed window is not selected");

        let mut registry =
            PresenterRegistry::<CountingPresenter>::new(plan(vec![spec(2, 1280, 720)]));

        let (ignored, removed) = route_catalog(
            &mut registry,
            &only,
            CatalogUpdate::Opened(catalog_info(8, 800, 600)),
        );
        assert!(ignored.is_empty(), "an unselected open asks for nothing");
        assert!(removed.is_empty());
        assert_eq!(
            registry.specs().count(),
            1,
            "an unselected window adds no slot"
        );

        let (opened, _) = route_catalog(
            &mut registry,
            &only,
            CatalogUpdate::Opened(catalog_info(7, 1024, 768)),
        );
        assert_eq!(opened, vec![AppAction::Open(spec(7, 1024, 768))]);
        assert_eq!(
            registry.specs().map(|spec| spec.id).collect::<Vec<_>>(),
            vec![2, 7]
        );

        let (duplicate, _) = route_catalog(
            &mut registry,
            &only,
            CatalogUpdate::Opened(catalog_info(7, 640, 480)),
        );
        assert!(
            duplicate.is_empty(),
            "a window already planned is not appended twice"
        );
        assert_eq!(registry.specs().filter(|spec| spec.id == 7).count(), 1);
    }

    /// Closing one catalog window removes exactly its slot and presenter.
    /// The sibling keeps its slot, its window and its running session.
    #[test]
    fn a_closed_window_closes_only_its_presenter() {
        let mut registry =
            PresenterRegistry::new(plan(vec![spec(2, 1280, 720), spec(7, 800, 600)]));
        registry
            .attach(
                2,
                winit_id(100),
                CountingPresenter {
                    redraws: 4,
                    stopped: false,
                },
            )
            .expect("the first spec has a slot");
        registry
            .attach(
                7,
                winit_id(101),
                CountingPresenter {
                    redraws: 9,
                    stopped: false,
                },
            )
            .expect("the second spec has a slot");

        let (actions, removed) =
            route_catalog(&mut registry, &CatalogMode::All, CatalogUpdate::Closed(2));

        assert_eq!(actions, vec![AppAction::CloseRemote(2)]);
        assert_eq!(removed.len(), 1, "one presenter is handed back to stop");
        let (window, presenter) = removed.into_iter().next().unwrap();
        assert_eq!(window, winit_id(100), "the closed window is the right one");
        assert_eq!(presenter.redraws, 4);

        assert!(
            registry.specs().all(|spec| spec.id != 2),
            "the closed window's slot is gone"
        );
        assert!(registry.window_for(2).is_none());
        assert_eq!(
            registry.specs().map(|spec| spec.id).collect::<Vec<_>>(),
            vec![7],
            "the sibling's slot is untouched"
        );

        let sibling = registry
            .presenter_mut(winit_id(101))
            .expect("the sibling presenter is still bound");
        assert_eq!(sibling.redraws, 9, "the sibling's state is untouched");
        assert!(!sibling.stopped, "the sibling's session keeps running");
    }

    /// A catalog change updates that window's planned picture in place and
    /// hands back no presenter: the existing session got its own
    /// `WindowChanged` and resubscribes itself.
    #[test]
    fn a_window_changed_updates_only_its_presenter() {
        let mut registry =
            PresenterRegistry::new(plan(vec![spec(2, 1280, 720), spec(7, 800, 600)]));
        registry
            .attach(
                2,
                winit_id(100),
                CountingPresenter {
                    redraws: 4,
                    stopped: false,
                },
            )
            .expect("the first spec has a slot");
        registry
            .attach(
                7,
                winit_id(101),
                CountingPresenter {
                    redraws: 9,
                    stopped: false,
                },
            )
            .expect("the second spec has a slot");

        let (actions, removed) = route_catalog(
            &mut registry,
            &CatalogMode::All,
            CatalogUpdate::Changed(catalog_info(7, 1024, 768)),
        );

        assert_eq!(actions, vec![AppAction::Changed(7, spec(7, 1024, 768))]);
        assert!(
            removed.is_empty(),
            "a change never restarts or re-dials a presenter"
        );
        assert_eq!(
            registry.spec_mut(7),
            Some(&mut spec(7, 1024, 768)),
            "the changed window's picture is updated"
        );
        assert_eq!(
            registry.spec_mut(2),
            Some(&mut spec(2, 1280, 720)),
            "the sibling's picture is exactly as it was"
        );
        assert_eq!(
            registry.presenter_mut(winit_id(101)).unwrap().redraws,
            9,
            "the changed presenter keeps its session and state"
        );
        assert!(
            !registry.presenter_mut(winit_id(101)).unwrap().stopped,
            "a change stops no presenter"
        );
        assert_eq!(
            registry.presenter_mut(winit_id(100)).unwrap().redraws,
            4,
            "the sibling presenter is untouched"
        );
    }

    /// A change for a window the app does not present changes nothing; it is
    /// not an implicit open.
    #[test]
    fn a_change_to_an_unpresented_window_changes_no_spec() {
        let mut registry =
            PresenterRegistry::<CountingPresenter>::new(plan(vec![spec(2, 1280, 720)]));

        let (actions, removed) = route_catalog(
            &mut registry,
            &CatalogMode::Only(HashSet::from([2])),
            CatalogUpdate::Changed(catalog_info(7, 1024, 768)),
        );

        assert!(actions.is_empty());
        assert!(removed.is_empty());
        assert_eq!(
            registry.specs().map(|spec| spec.id).collect::<Vec<_>>(),
            vec![2],
            "a change never adds a slot"
        );
        assert_eq!(registry.spec_mut(2), Some(&mut spec(2, 1280, 720)));
    }

    /// The catalog's committed picture is the only size. A zero-size open
    /// adds no slot and a zero-size change leaves the old picture untouched:
    /// neither is replaced by a default.
    #[test]
    fn a_zero_size_catalog_window_is_refused_not_defaulted() {
        let mut registry =
            PresenterRegistry::<CountingPresenter>::new(plan(vec![spec(2, 1280, 720)]));

        let (opened, removed) = route_catalog(
            &mut registry,
            &CatalogMode::All,
            CatalogUpdate::Opened(catalog_info(7, 0, 720)),
        );
        assert!(opened.is_empty(), "a zero-width window is not presentable");
        assert!(removed.is_empty());
        assert_eq!(
            registry.specs().map(|spec| spec.id).collect::<Vec<_>>(),
            vec![2],
            "the refused window leaves no slot"
        );

        let (changed, removed) = route_catalog(
            &mut registry,
            &CatalogMode::All,
            CatalogUpdate::Changed(catalog_info(2, 1280, 0)),
        );
        assert!(changed.is_empty(), "a zero-height picture is not applied");
        assert!(removed.is_empty());
        assert_eq!(
            registry.spec_mut(2),
            Some(&mut spec(2, 1280, 720)),
            "the old picture stands rather than a default"
        );
    }

    /// A presenter whose connection ended is the only one selected for
    /// closure. Its siblings keep their sessions: no `stop_all`, no cascade.
    #[test]
    fn a_presenter_connection_failure_keeps_its_siblings() {
        let mut registry =
            PresenterRegistry::new(plan(vec![spec(2, 1280, 720), spec(7, 800, 600)]));
        registry
            .attach(
                2,
                winit_id(100),
                CountingPresenter {
                    redraws: 4,
                    stopped: true,
                },
            )
            .expect("the first spec has a slot");
        registry
            .attach(
                7,
                winit_id(101),
                CountingPresenter {
                    redraws: 9,
                    stopped: false,
                },
            )
            .expect("the second spec has a slot");

        let ended = presenters_to_close(&mut registry, |presenter| presenter.stopped);
        assert_eq!(
            ended,
            vec![winit_id(100)],
            "only the failed presenter is selected for closure"
        );

        for window in ended {
            let (_spec, presenter) = registry.remove(window).expect("the failed presenter");
            assert!(
                presenter.stopped,
                "the presenter taken out is the one whose connection ended"
            );
        }

        assert_eq!(registry.len(), 1, "the sibling stays bound");
        let sibling = registry
            .presenter_mut(winit_id(101))
            .expect("the sibling presenter keeps running");
        assert!(!sibling.stopped);
        assert_eq!(sibling.redraws, 9);
    }

    /// `apply_catalog` is the interface Task 10 will call: it updates the
    /// registry and returns intent, but creates no native window or presenter
    /// itself. Even a zero-presenter app can follow the catalog.
    #[tokio::test]
    async fn apply_catalog_records_intent_without_creating_a_window() {
        let ticket = nesclient::NestriTicket::new(
            iroh::EndpointAddr::from(iroh::SecretKey::generate().public()),
            "apply-catalog-test".to_owned(),
        );
        let config = MultiConfig {
            ticket,
            codec: nesrecon::VideoCodec::H264,
            bitrate_kbps: 4_000,
        };
        let mut app = MultiWindowApp::new(
            plan(vec![spec(2, 1280, 720)]),
            config,
            CatalogMode::Only(HashSet::from([7])),
            Arc::new(AtomicBool::new(false)),
        );

        let opened = app.apply_catalog(CatalogUpdate::Opened(catalog_info(7, 1024, 768)));
        assert_eq!(opened, vec![AppAction::Open(spec(7, 1024, 768))]);
        assert_eq!(
            app.presenters
                .specs()
                .map(|spec| spec.id)
                .collect::<Vec<_>>(),
            vec![2, 7]
        );
        assert_eq!(
            app.presenters.len(),
            0,
            "the app records a spec; it creates no presenter without an event loop"
        );

        let ignored = app.apply_catalog(CatalogUpdate::Opened(catalog_info(8, 800, 600)));
        assert!(ignored.is_empty(), "Only([7]) ignores window 8");
        assert_eq!(app.presenters.specs().count(), 2);

        let changed = app.apply_catalog(CatalogUpdate::Changed(catalog_info(7, 640, 480)));
        assert_eq!(changed, vec![AppAction::Changed(7, spec(7, 640, 480))]);
        assert_eq!(app.presenters.spec_mut(7), Some(&mut spec(7, 640, 480)));

        let primary = app.apply_catalog(CatalogUpdate::Primary(Some(7)));
        assert!(primary.is_empty(), "Primary is not a presentation change");

        let closed = app.apply_catalog(CatalogUpdate::Closed(7));
        assert_eq!(closed, vec![AppAction::CloseRemote(7)]);
        assert_eq!(
            app.presenters
                .specs()
                .map(|spec| spec.id)
                .collect::<Vec<_>>(),
            vec![2],
            "the closed window's slot is gone; the startup window remains"
        );
    }

    /// The registry helpers used by the catalog route: append one slot,
    /// mutate it in place, resolve its bound window and remove exactly it.
    #[test]
    fn registry_spec_helpers_add_change_look_up_and_remove() {
        let mut registry = PresenterRegistry::new(plan(vec![spec(2, 1280, 720)]));
        registry
            .attach(2, winit_id(100), CountingPresenter::default())
            .expect("the first spec has a slot");

        assert_eq!(registry.window_for(2), Some(winit_id(100)));
        assert_eq!(registry.window_for(7), None);

        assert!(registry.add_spec(spec(7, 800, 600)));
        assert_eq!(
            registry.specs().map(|spec| spec.id).collect::<Vec<_>>(),
            vec![2, 7]
        );
        assert!(
            !registry.add_spec(spec(7, 640, 480)),
            "a window has one slot, not two"
        );

        let changed = registry.spec_mut(7).expect("the appended slot exists");
        changed.width = 1024;
        assert_eq!(registry.spec_mut(7), Some(&mut spec(7, 1024, 600)));
        assert_eq!(
            registry.window_for(7),
            None,
            "an added spec has no presenter until it is attached"
        );

        let (removed, bound) = registry
            .remove_spec(7)
            .expect("the appended spec can be removed");
        assert_eq!(removed, spec(7, 1024, 600));
        assert!(bound.is_none(), "the added spec had no presenter");

        let (removed, bound) = registry
            .remove_spec(2)
            .expect("the bound spec can be removed");
        assert_eq!(removed, spec(2, 1280, 720));
        assert_eq!(
            bound.map(|(window, presenter)| (window, presenter.redraws)),
            Some((winit_id(100), 0))
        );
        assert!(registry.specs().next().is_none());
        assert!(registry.remove_spec(99).is_none());
    }
}
