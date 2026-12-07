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
//! `main` chooses between this app and the single-window [`crate::NestriApp`]
//! from the CLI selection: `--all` and `--windows` present a plan, while
//! `--window` and no flag keep the single-window path.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nesclient::NestriTicket;
use nesprotocol::v4::control::{ControlMessage, WindowInfo};
use nesprotocol::v4::ids::WindowId as RemoteWindowId;
use nesprotocol::v4::input::{CONTROL_RELEASE_RELEASED, CursorPresence};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::{Window, WindowId};

use nesrecon::{PresentSurface, Reconstructor};

use crate::WinitSurface;
use crate::debug_overlay::DebugOverlay;
use crate::input::KeyMode;
use crate::multi::catalog::CatalogUpdate;
use crate::multi::cursors::{RemoteCursors, picture_coordinates, picture_rect};
use crate::multi::input::{
    ControlState, ControlUi, InputRoute, MenuAction, PresenceTracker, UiKeyEvent, draw_control_menu,
};
use crate::multi::placement::{FocusOwner, MonitorRect, PlacementMemory};
use crate::multi::plan::{WindowPlan, WindowSpec};
use crate::multi::presenter::{
    PresenterSession, presenter_profile, start_supervised_presenter_session,
};
use crate::v4::{SessionCommand, V4SessionConfig, v4_id_from_codec};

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
/// asks the session to finish, and the field order joins the decoder before
/// the renderer destroys the shared device.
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
    /// This presenter's side of the window's control handoff: viewer by
    /// default, controller only while a grant that answered its own request
    /// applies. It holds the local menu and every held key/button.
    pub control: ControlUi,
    /// The scene this presenter draws over its picture: remote cursors today,
    /// and any future picture-space overlay. Created once so the glyph atlas
    /// outlives a frame.
    pub paint: crate::overlay::PaintOverlay,
    /// Pointer buttons and coalesced, rate-limited presence for this
    /// presenter. Presence is sent for every presenter, not only the
    /// controller, so this cannot be the input layer's held-button map: that
    /// one only records a controller's buttons and is empty for a viewer.
    pub(crate) presence: PresenceTracker,
}

impl Drop for Presenter {
    fn drop(&mut self) {
        self.renderer.release_decoded_pictures();
        // The cursor painter owns device objects built for this surface's
        // swapchain format. Wait idle before releasing them, exactly as the
        // single-window app does, or a recorded scene could still be running.
        unsafe {
            let _ = self.renderer.ctx.wait_idle();
            self.paint.destroy(&self.renderer.ctx.device);
        }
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
    ///
    /// `audio_owner` is the app's one-owner decision and must be the same
    /// value the matching [`presenter_profile`] was built with; the presenter
    /// checks the two agree before it dials.
    pub fn presenter_config(&self, spec: &WindowSpec, audio_owner: bool) -> V4SessionConfig {
        V4SessionConfig {
            ticket: self.ticket.clone(),
            codec: self.codec,
            bitrate_kbps: self.bitrate_kbps,
            window: Some(spec.id),
            window_explicit: true,
            window_size: Some((spec.width, spec.height)),
            audio_owner,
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

/// One event from the follow-up catalog connection to the running app.
///
/// The catalog connection is spawned on the app's runtime and reaches the
/// event loop through its proxy. `Update` is a catalog change to apply.
/// `Lost` and `Closed` are the end of that read: they are recorded, never
/// applied as a teardown, because a catalog read failing says nothing about
/// the streaming connection each presenter owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogEvent {
    /// A window opened, changed or closed, or the primary hint moved.
    Update(CatalogUpdate),
    /// The catalog read failed. The message is why.
    Lost(String),
    /// The host closed the catalog connection cleanly.
    Closed,
}

/// The reason a catalog event ends the catalog read, or `None` for an update.
///
/// This is the complete effect of `Lost`/`Closed`: one recorded string. Keeping
/// it a pure function makes the non-destructive rule testable without an event
/// loop, and keeps a catalog end structurally unable to reach a presenter.
pub(crate) fn catalog_end_reason(event: &CatalogEvent) -> Option<String> {
    match event {
        CatalogEvent::Lost(reason) => Some(reason.clone()),
        CatalogEvent::Closed => Some("the v4 host closed the catalog connection".to_owned()),
        CatalogEvent::Update(_) => None,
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

    /// The presenter bound to a remote window, for control state keyed by the
    /// host's id rather than the native window.
    pub(crate) fn presenter_for_spec_mut(&mut self, spec: RemoteWindowId) -> Option<&mut P> {
        self.slots
            .iter_mut()
            .find(|slot| slot.spec.id == spec)
            .and_then(|slot| slot.bound.as_mut().map(|bound| &mut bound.presenter))
    }

    /// The presenter bound to a remote window, read only.
    pub(crate) fn presenter_for_spec(&self, spec: RemoteWindowId) -> Option<&P> {
        self.slots
            .iter()
            .find(|slot| slot.spec.id == spec)
            .and_then(|slot| slot.bound.as_ref().map(|bound| &bound.presenter))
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
    /// Windows with an `Open` that has not been realized yet: the startup
    /// plan's slots plus any window the catalog admitted later. Liveness counts
    /// these beside bound presenters, so a planned or admitted window waiting
    /// for its native window does not make the app look finished. A slot
    /// emptied by a user close is not in this set.
    pending_opens: HashSet<RemoteWindowId>,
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
    /// Why the follow-up catalog connection stopped, if it has. Recorded, not
    /// acted on: a lost catalog leaves every presenter running.
    catalog_lost: Option<String>,
    /// Remote windows the user closed in this process. A catalog replay for one
    /// of these is not a new window: its empty slot stays empty until the host
    /// reports a `Closed`, which clears the marker and lets a later `Opened`
    /// (a genuinely new window) be admitted again.
    user_closed: HashSet<RemoteWindowId>,
    /// How a controller's keys are expressed: the client's layout (logical,
    /// the default) or physical HID positions. Applying it to a presenter
    /// changes its next mapped event, not its lease.
    pub input_mode: KeyMode,
    /// The app's one debug/control overlay. The menu text is the open
    /// presenter's `control_menu`; no display is created here.
    pub overlay: DebugOverlay,
    /// Where every remote presenter's pointer is, per window. Presence is
    /// app-level because a presenter receives only the windows it presents,
    /// but the map is one so a disconnect removal can clear it once.
    pub cursors: RemoteCursors,
    /// Which remote window's menu currently owns `overlay.control`.
    control_menu_window: Option<RemoteWindowId>,
    /// The run's one audio owner: the first presenter whose session started.
    ///
    /// Ownership is claimed once and never moves. A second owner would make
    /// the host fan the same session mix out to two connections, and each
    /// would play it. The cost of a fixed owner is recorded: if this window
    /// closes, the run has no audio until relaunch.
    audio_owner: Option<RemoteWindowId>,
}

impl MultiWindowApp {
    /// `catalog` decides which windows the host opens later; the plan passed
    /// here is already the selection for the windows present at startup.
    ///
    /// The mode must admit every planned id, or a planned window's own
    /// `Opened` replay would be ignored. Task 10 builds both from the same CLI
    /// selection; the assert catches a caller that lets them disagree.
    pub fn new(
        plan: WindowPlan,
        config: MultiConfig,
        catalog: CatalogMode,
        stop: Arc<AtomicBool>,
    ) -> Self {
        for spec in &plan.windows {
            debug_assert!(
                catalog.admits(spec.id),
                "planned window {} is not admitted by CatalogMode",
                spec.id
            );
        }
        let pending_opens = plan.windows.iter().map(|spec| spec.id).collect();
        Self {
            presenters: PresenterRegistry::new(plan),
            config,
            catalog,
            stop,
            pending_opens,
            placement: PlacementMemory::new(),
            focus: FocusOwner::default(),
            runtime: tokio::runtime::Handle::current(),
            last_redraw: HashMap::new(),
            started: false,
            catalog_lost: None,
            user_closed: HashSet::new(),
            input_mode: KeyMode::Logical,
            overlay: DebugOverlay::new(),
            cursors: RemoteCursors::new(),
            control_menu_window: None,
            audio_owner: None,
        }
    }

    /// Choose how a controller's keys are expressed.
    ///
    /// A held key keeps the mode it was pressed in; only the next mapped event
    /// uses the new one. This changes no lease and no subscription.
    pub fn set_input_mode(&mut self, mode: KeyMode) {
        self.input_mode = mode;
        for (_window, _spec, presenter) in self.presenters.iter_mut() {
            presenter.control.set_mode(mode);
        }
    }

    /// Ask the host for one presented window's input lease.
    ///
    /// Only a window this app presents can be asked for: with no presenter
    /// bound there is no session to send through and no state to become a
    /// controller. Returns the request's local correlation id, or `None` when
    /// the window is not presented or this presenter is already asking or
    /// driving.
    pub fn request_control(&mut self, window: RemoteWindowId) -> Option<u64> {
        let presenter = self.presenters.presenter_for_spec_mut(window)?;
        let (request_id, message) = control_request_for(true, &mut presenter.control)?;
        presenter
            .session
            .session
            .send_command(SessionCommand::Control(message));
        tracing::info!(window, request_id, "requesting control");
        Some(request_id)
    }

    /// Give a window's lease up, releasing every held key and button first.
    ///
    /// Returns `false` when the presenter was already a viewer. The releases
    /// and the `ControlReleased` share the one ordered command queue, so the
    /// host never sees the release before the ups it ends and a close cannot
    /// discard them.
    pub fn release_control(&mut self, window: RemoteWindowId) -> bool {
        let Some(presenter) = self.presenters.presenter_for_spec_mut(window) else {
            return false;
        };
        if presenter.control.state() == ControlState::Viewer {
            return false;
        }
        for release in presenter.control.release_control() {
            presenter
                .session
                .session
                .send_command(SessionCommand::Input(release));
        }
        presenter
            .session
            .session
            .send_command(SessionCommand::Control(ControlMessage::ControlReleased {
                window,
                reason: CONTROL_RELEASE_RELEASED,
            }));
        tracing::info!(window, "released control");
        true
    }

    /// Apply a grant only when it answers this presenter's own request.
    ///
    /// The host unicasts `ControlGranted` to the requester's connection; it
    /// does not broadcast a grant to the window's other viewers, so a bystander
    /// never runs this path and never releases another client's lease. A grant
    /// that arrives with no request in flight is therefore this client's own
    /// abandoned request, not a neighbour's: ignoring it would leave the host
    /// believing this presenter controls the window while it captures nothing,
    /// until the 900 s idle timeout, so the lease is recorded and handed
    /// straight back. Returns `true` exactly when the presenter moved to
    /// controller.
    pub fn apply_input_grant(&mut self, window: RemoteWindowId, lease: u64) -> bool {
        let Some(presenter) = self.presenters.presenter_for_spec_mut(window) else {
            return false;
        };
        let (accepted, commands) = grant_intent(&mut presenter.control, lease);
        for command in commands {
            presenter.session.session.send_command(command);
        }
        if accepted {
            tracing::info!(window, lease, "control granted");
        } else {
            tracing::info!(
                window,
                lease,
                "a grant that did not answer this presenter's request was released"
            );
        }
        accepted
    }

    /// This window's control state, if it is presented.
    pub fn control_state(&self, window: RemoteWindowId) -> Option<ControlState> {
        self.presenters
            .presenter_for_spec(window)
            .map(|presenter| presenter.control.state())
    }

    /// The control menu's text for one presented window, when it is open.
    ///
    /// This is what a [`crate::debug_overlay::DebugOverlay`] draws as its
    /// `control` block; the menu itself is local UI and sends nothing.
    pub fn control_menu(&self, window: RemoteWindowId) -> Option<String> {
        self.presenters
            .presenter_for_spec(window)
            .filter(|presenter| presenter.control.overlay_open())
            .map(|presenter| presenter.control.control_menu_text())
    }

    /// Answer a relayed control request for one presented window.
    ///
    /// Accepting releases every held key and button before the decision, then
    /// hands the lease away; declining keeps it. Returns `false` when no
    /// request was pending. The host answers the requester with the grant or a
    /// rejection, and this presenter returns to viewer when the release lands.
    pub fn decide_control(&mut self, window: RemoteWindowId, accept: bool) -> bool {
        let Some(presenter) = self.presenters.presenter_for_spec_mut(window) else {
            return false;
        };
        let decision = presenter.control.resolve_request(accept);
        let Some(request_id) = decision.request_id else {
            return false;
        };
        for release in decision.releases {
            presenter
                .session
                .session
                .send_command(SessionCommand::Input(release));
        }
        presenter
            .session
            .session
            .send_command(SessionCommand::Control(ControlMessage::ControlDecision {
                request_id,
                accept,
            }));
        tracing::info!(window, request_id, accept, "answered a control request");
        true
    }

    /// Run one local menu command for a presented window.
    ///
    /// The menu never sends game input; each action becomes the lease message
    /// (or local toggle) it names. `R` asks when watching and gives up the
    /// lease otherwise, matching the single menu entry per state.
    fn menu_action(&mut self, window: RemoteWindowId, action: MenuAction) {
        match action {
            MenuAction::RequestOrRelease => match self.control_state(window) {
                Some(ControlState::Viewer) => {
                    self.request_control(window);
                }
                Some(_) => {
                    self.release_control(window);
                }
                None => {}
            },
            MenuAction::Grant => {
                self.decide_control(window, true);
            }
            MenuAction::Decline => {
                self.decide_control(window, false);
            }
            MenuAction::ToggleCursors => {
                if let Some(presenter) = self.presenters.presenter_for_spec_mut(window) {
                    presenter.control.toggle_remote_cursors();
                }
            }
        }
        self.sync_control_overlay(window);
    }

    /// Point `DebugOverlay.control` at the menu that is actually open.
    ///
    /// One overlay belongs to the app, so only the window whose menu owns it
    /// may write the text; a closed menu clears it when it was the owner.
    fn sync_control_overlay(&mut self, window: RemoteWindowId) {
        if let Some(text) = self.control_menu(window) {
            self.overlay.control = Some(text);
            self.control_menu_window = Some(window);
        } else if self.control_menu_window == Some(window) {
            self.overlay.control = None;
            self.control_menu_window = None;
        }
    }

    /// Forget the control menu text if `window` owned it.
    fn clear_control_overlay_for(&mut self, window: RemoteWindowId) {
        if self.control_menu_window == Some(window) {
            self.overlay.control = None;
            self.control_menu_window = None;
        }
    }

    /// Open one native window and one presenter per planned spec.
    fn open_presenters(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let specs: Vec<WindowSpec> = self.presenters.specs().cloned().collect();
        if specs.is_empty() {
            bail!("the v4 window plan is empty; there is nothing to present");
        }
        // Refuse a duplicate plan before a single window, device or session
        // exists, so there is nothing half-built to tear down.
        ensure_unique_specs(&specs)?;

        for spec in specs {
            self.open_window(event_loop, spec)?;
        }
        Ok(())
    }

    /// Open one native window and one presenter for `spec`.
    ///
    /// This is the startup path factored out so a catalog `Open` can be
    /// realized after the event loop is running. It creates the window,
    /// renderer, profile and session, binds them to the spec's slot and records
    /// the new window's idle-redraw floor. A spec that already has a bound
    /// presenter is a no-op: a replayed `Opened` must not create a second
    /// window. A slot that exists empty is refreshed to `spec` and bound.
    pub fn open_window(&mut self, event_loop: &ActiveEventLoop, spec: WindowSpec) -> Result<()> {
        let id = spec.id;
        // Resolve this before creating anything: one remote window has one
        // presenter, and a second winit window for it would be unmatchable.
        if self.presenters.window_for(id).is_some() {
            tracing::debug!(window = id, "window is already presented");
            self.pending_opens.remove(&id);
            return Ok(());
        }
        if spec.width == 0 || spec.height == 0 {
            self.pending_opens.remove(&id);
            bail!("window {id} has no picture size");
        }
        let result = self.open_window_unbound(event_loop, spec);
        // Whether the open succeeded or not, it is no longer waiting for this
        // handler. A failed open leaves no pending window behind.
        self.pending_opens.remove(&id);
        result
    }

    /// Build the presenter for `spec` after the bound-id check, admitting or
    /// refreshing its slot first.
    fn open_window_unbound(
        &mut self,
        event_loop: &ActiveEventLoop,
        spec: WindowSpec,
    ) -> Result<()> {
        let Some(spec) = admit_spec(&mut self.presenters, spec) else {
            // The id became bound between the check and here, or the slot is
            // already presented; either way there is nothing to create.
            return Ok(());
        };
        // Placement is a function of the spec's position in the plan. A window
        // appended by the catalog is placed after the planned ones.
        let index = self
            .presenters
            .specs()
            .position(|planned| planned.id == spec.id)
            .unwrap_or_default();
        // The plan has no notion of which display a remote window belongs to,
        // so every presenter is placed against the same monitor choice.
        let monitor = presentation_monitor(event_loop);

        let mut attrs = Window::default_attributes()
            .with_title(format!("Nestri window {}", spec.id))
            .with_inner_size(PhysicalSize::new(spec.width, spec.height));
        // Placement is in physical pixels, the same units as the inner size
        // and as `Resized`. A platform that reports no monitor rectangle has
        // nothing to place against; where a platform places windows itself
        // (Wayland compositors do), the request is simply not honoured.
        if let Some(monitor) = monitor {
            let (x, y) = self
                .placement
                .place(spec.id, index, (spec.width, spec.height), monitor);
            attrs = attrs.with_position(PhysicalPosition::new(x, y));
            tracing::debug!(window = spec.id, x, y, "placing presenter");
        }
        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .with_context(|| format!("opening the native window for {}", spec.id))?,
        );
        // Input-method commits are routed to this presenter as text.
        window.set_ime_allowed(true);

        let surface: Arc<dyn PresentSurface> = Arc::new(WinitSurface(window.clone()));
        // A cursor of its own until a session hands over the host's.
        let cursor_state = Arc::new(tokio::sync::Mutex::new(nesrecon::CursorState::default()));
        let renderer = Reconstructor::new(surface, cursor_state)
            .with_context(|| format!("building the renderer for window {}", spec.id))?;

        let audio_owner = is_audio_owner(self.audio_owner, spec.id);
        let profile = presenter_profile(
            v4_id_from_codec(self.config.codec),
            &spec,
            self.config.bitrate_kbps,
            audio_owner,
        )
        .with_context(|| format!("negotiating the profile for window {}", spec.id))?;

        // One presenter, one stop. A stream ending or a window vanishing
        // closes this presenter only; the app-level stop remains the
        // all-windows exit in `about_to_wait`.
        let stop = Arc::new(AtomicBool::new(false));
        let session = start_supervised_presenter_session(
            self.config.presenter_config(&spec, audio_owner),
            profile,
            window.clone(),
            renderer.shared_decode_device(),
            &self.runtime,
            stop.clone(),
        )
        .with_context(|| format!("starting the v4 session for window {}", spec.id))?;
        // Claim the mix only once this session really started, so a window
        // that failed to open does not permanently burn the one owner slot.
        if audio_owner {
            self.audio_owner.get_or_insert(spec.id);
        }

        let window_id = window.id();
        let mut control = ControlUi::new(spec.id);
        control.set_mode(self.input_mode);
        let presenter = Presenter {
            window,
            session,
            renderer,
            stop,
            surface_size: (spec.width, spec.height),
            control,
            paint: crate::overlay::PaintOverlay::new(),
            presence: PresenceTracker::new(),
        };
        if let Err(mut rejected) = self.presenters.attach(spec.id, window_id, presenter) {
            // Backstop only: duplicate admission and winit's unique WindowIds
            // should make this unreachable. Keep the window alive across the
            // drop and tear the presenter down cleanly.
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
        Ok(())
    }

    /// Ask the session driver to finish. Decoded pictures are released by
    /// [`Presenter`]'s drop, before the decoder and device it shares go.
    fn stop_presenter(presenter: &mut Presenter) {
        presenter.session.session.finish();
    }

    /// Give a closing presenter's lease up and release everything it held,
    /// then ask the driver to finish.
    ///
    /// Everything is queued in order on the one command channel; the driver
    /// drains it before it exits, so the host never keeps a key or a lease
    /// whose window is gone from this client.
    fn release_presenter_control(presenter: &mut Presenter) {
        // Queue first: the supervisor checks this flag before every retry, and
        // the driver ends on `Finish` in the same ordered queue. Setting it
        // before the queue is filled would let the driver see a stop with
        // nothing left to read.
        let commands = shutdown_commands(&mut presenter.control);
        queue_shutdown(
            commands,
            |command| presenter.session.session.send_command(command),
            &presenter.stop,
        );
    }

    /// Apply one catalog follow-up to the presenter set.
    ///
    /// The registry's specs are updated here and any presenter the catalog
    /// closed is stopped and dropped, but no native window can be created:
    /// this has no [`ActiveEventLoop`]. The returned actions are the intent
    /// [`Self::apply_actions`] realizes with the event loop. In particular a
    /// `Changed` only updates the expected picture; the presenter's existing v4
    /// session receives its own host `WindowChanged` and resubscribes itself,
    /// so this never re-dials or restarts a presenter.
    pub fn apply_catalog(&mut self, update: CatalogUpdate) -> Vec<AppAction> {
        // A host `Closed` is the end of the window the user closed: the id is
        // forgotten, so a later `Opened` for it is a genuinely new window. The
        // close itself does not reopen anything.
        if let CatalogUpdate::Closed(id) = &update {
            self.user_closed.remove(id);
        }
        let (actions, removed) = route_catalog(
            &mut self.presenters,
            &self.catalog,
            &self.user_closed,
            update,
        );
        for (window, mut presenter) in removed {
            // The native window outlives the presenter: the renderer destroys
            // its surface on that window during the presenter's drop.
            let window_keepalive = presenter.window.clone();
            self.clear_control_overlay_for(presenter.control.window());
            if let Ok(remote) = u32::try_from(presenter.control.window()) {
                self.cursors.remove_window(remote);
            }
            Self::release_presenter_control(&mut presenter);
            drop(presenter);
            drop(window_keepalive);
            self.last_redraw.remove(&window);
            self.focus.release(window);
        }
        // An `Open` is admitted but not presented until `apply_actions` has the
        // event loop. Remember it as live work so an intervening
        // `about_to_wait` cannot mistake the app for finished.
        for action in &actions {
            match action {
                AppAction::Open(spec) => {
                    self.pending_opens.insert(spec.id);
                }
                AppAction::CloseRemote(id) => {
                    self.pending_opens.remove(id);
                }
                _ => {}
            }
        }
        actions
    }

    /// Realize catalog actions with the event loop.
    ///
    /// `Open` creates exactly one native window and presenter through
    /// [`Self::open_window`]. `CloseRemote` is normally already applied by
    /// [`Self::apply_catalog`]; if a presenter is still bound it is closed
    /// here, and a repeated action finds nothing. `Changed` is deliberately
    /// inert: the spec was updated in place and the presenter's existing v4
    /// session resubscribes itself after the host's own `WindowChanged`.
    pub fn apply_actions(&mut self, event_loop: &ActiveEventLoop, actions: Vec<AppAction>) {
        for action in actions {
            match action {
                AppAction::Open(spec) => {
                    if let Err(error) = self.open_window(event_loop, spec) {
                        tracing::error!("catalog window open failed: {error:#}");
                    }
                }
                AppAction::CloseRemote(id) => {
                    // Idempotent whether `apply_catalog` already removed the
                    // presenter or this action is being replayed: only a still
                    // bound window is closed.
                    if let Some(window) = self.presenters.window_for(id) {
                        self.close_presenter(window, false);
                    }
                    self.pending_opens.remove(&id);
                }
                AppAction::Changed(id, spec) => {
                    tracing::debug!(
                        window = id,
                        width = spec.width,
                        height = spec.height,
                        "catalog picture change already applied"
                    );
                }
                AppAction::Close(_)
                | AppAction::Redraw(_)
                | AppAction::Focus(_)
                | AppAction::Resize(..)
                | AppAction::Ignore => {
                    // Window-event actions are not catalog work.
                }
            }
        }
        if !self.is_live() {
            self.stop.store(true, Ordering::SeqCst);
            event_loop.exit();
        }
    }

    /// Apply one event from the follow-up catalog connection.
    ///
    /// `Update` is the only event that changes the presenter set: the registry
    /// is updated without an event loop, then the returned actions are
    /// realized with one. `Lost` and `Closed` record why the catalog read
    /// ended and do nothing else -- no presenter is stopped, no slot is
    /// removed and the app-level stop is untouched, because each presenter's
    /// stream is its own connection and does not depend on this one.
    pub fn user_event(&mut self, event_loop: &ActiveEventLoop, event: CatalogEvent) {
        match event {
            CatalogEvent::Update(update) => {
                let actions = self.apply_catalog(update);
                self.apply_actions(event_loop, actions);
            }
            other => {
                self.note_catalog_end(other);
            }
        }
    }

    /// Record a `Lost` or `Closed` catalog event. `true` when it was one.
    ///
    /// The whole effect of a catalog end is the one recorded reason. This
    /// helper deliberately has no access to a presenter, a spec, a pending open
    /// or the stop flag, so a lost discovery connection cannot be mistaken for
    /// a streaming failure.
    fn note_catalog_end(&mut self, event: CatalogEvent) -> bool {
        let Some(reason) = catalog_end_reason(&event) else {
            return false;
        };
        match &event {
            CatalogEvent::Lost(reason) => tracing::warn!(
                reason = %reason,
                "the v4 catalog connection was lost; presenters keep running"
            ),
            CatalogEvent::Closed => {
                tracing::info!("the v4 host closed the catalog connection; presenters keep running")
            }
            CatalogEvent::Update(_) => return false,
        }
        self.catalog_lost = Some(reason);
        true
    }

    /// Why the catalog connection stopped, if it has. `None` while it is live.
    pub fn catalog_lost(&self) -> Option<&str> {
        self.catalog_lost.as_deref()
    }

    /// Route one native window's key, pointer or focus event to its presenter.
    ///
    /// The presenter's [`ControlUi`] is the whole policy: a viewer's key opens
    /// the menu on the chord and is otherwise dropped; a controller's mapped
    /// event is queued on that presenter's session, already carrying the
    /// remote window id. Losing focus releases everything held and gives the
    /// lease back, so the host never keeps a key this client stopped holding.
    fn route_input(&mut self, window: WindowId, remote: RemoteWindowId, event: &WindowEvent) {
        let mut refresh_overlay = false;
        let mut menu_action = None;
        let picture_size = self
            .presenters
            .spec_for(window)
            .map(|spec| (spec.width, spec.height))
            .unwrap_or((0, 0));
        {
            let Some(presenter) = self.presenters.presenter_mut(window) else {
                return;
            };
            match event {
                WindowEvent::ModifiersChanged(modifiers) => {
                    presenter.control.set_modifiers(modifiers.state());
                }
                WindowEvent::KeyboardInput { event, .. } => {
                    let key = UiKeyEvent::from_winit(event);
                    match presenter.control.key(&key) {
                        InputRoute::Send(input) => {
                            if !presenter
                                .session
                                .session
                                .send_command(SessionCommand::Input(input))
                            {
                                tracing::warn!(
                                    window = remote,
                                    "session command queue closed; dropping an input event"
                                );
                            }
                        }
                        InputRoute::Toggled => {
                            refresh_overlay = true;
                            tracing::info!(window = remote, "control menu opened");
                        }
                        InputRoute::Menu(action) => menu_action = Some(action),
                        InputRoute::Dropped => {}
                    }
                }
                WindowEvent::Ime(ime) => {
                    if let InputRoute::Send(input) = presenter.control.ime_event(ime) {
                        presenter
                            .session
                            .session
                            .send_command(SessionCommand::Input(input));
                    }
                }
                WindowEvent::CursorMoved { position, .. } => {
                    let (x, y) =
                        normalized_position(*position, presenter.surface_size, picture_size);
                    if let InputRoute::Send(input) = presenter.control.pointer_motion(x, y) {
                        presenter
                            .session
                            .session
                            .send_command(SessionCommand::Input(input));
                    }
                    Self::queue_presence(presenter, remote, false);
                    Self::flush_presence(presenter, false);
                }
                WindowEvent::MouseInput { state, button, .. } => {
                    let Some(button) = pointer_button(*button) else {
                        return;
                    };
                    let pressed = *state == winit::event::ElementState::Pressed;
                    if let InputRoute::Send(input) =
                        presenter.control.pointer_button(button, pressed)
                    {
                        presenter
                            .session
                            .session
                            .send_command(SessionCommand::Input(input));
                    }
                    // The presence mask is independent of the input route: a
                    // viewer's button is not applied to a seat, but other
                    // viewers still see it held.
                    presenter.presence.set_button(button, pressed);
                    Self::queue_presence(presenter, remote, false);
                    Self::flush_presence(presenter, true);
                }
                WindowEvent::CursorLeft { .. } => {
                    // The pointer left this window: its cursor must go from
                    // the other viewers, not freeze where it last was.
                    Self::queue_presence(presenter, remote, true);
                    Self::flush_presence(presenter, true);
                }
                WindowEvent::MouseWheel { delta, .. } => {
                    let (horizontal, amount) = wheel_delta(delta);
                    if let InputRoute::Send(input) = presenter.control.scroll(horizontal, amount) {
                        presenter
                            .session
                            .session
                            .send_command(SessionCommand::Input(input));
                    }
                }
                WindowEvent::Focused(false) => {
                    let was_controller = presenter.control.is_controller();
                    for release in presenter.control.focus_lost() {
                        presenter
                            .session
                            .session
                            .send_command(SessionCommand::Input(release));
                    }
                    if was_controller {
                        presenter
                            .session
                            .session
                            .send_command(SessionCommand::Control(
                                ControlMessage::ControlReleased {
                                    window: remote,
                                    reason: CONTROL_RELEASE_RELEASED,
                                },
                            ));
                        tracing::info!(
                            window = remote,
                            "window lost focus; released held input and the lease"
                        );
                    }
                    refresh_overlay = true;
                }
                _ => {}
            }
        }

        // The menu action changes app-level state (a lease message), so it runs
        // after the presenter borrow ends.
        if let Some(action) = menu_action {
            self.menu_action(remote, action);
        } else if refresh_overlay {
            self.sync_control_overlay(remote);
        }
    }

    /// Remember this presenter's own pointer position for `remote`.
    ///
    /// Presence is not input and is not gated by the lease: a viewer that has
    /// selected a window still tells the host where its pointer is, so the
    /// window's other viewers can see it. `connection` is 0 because a client
    /// has no host connection id; the host fills it in.
    ///
    /// This only records the latest position. [`Self::flush_presence`] decides
    /// when it goes on the wire, so a burst of motion costs one control frame.
    fn queue_presence(presenter: &mut Presenter, remote: RemoteWindowId, removed: bool) {
        let pointer = presenter.control.pointer();
        presenter.presence.queue(remote, pointer, removed);
    }

    /// Send the coalesced presence when the rate allows, or when forced.
    ///
    /// `force` is for a button change and for [`WindowEvent::CursorLeft`]:
    /// those change what other viewers should see at once, not merely where a
    /// moving pointer is. A queue that has closed is the session ending, so the
    /// update is dropped rather than retried.
    fn flush_presence(presenter: &mut Presenter, force: bool) {
        let Some(presence) = presenter.presence.take_due(force, Instant::now()) else {
            return;
        };
        if !presenter
            .session
            .session
            .send_command(SessionCommand::Control(ControlMessage::CursorPresence(
                presence,
            )))
        {
            tracing::warn!(
                window = presence.window,
                "session command queue closed; dropping a presence update"
            );
        }
    }

    /// Deliver every host control frame each presenter has received.
    ///
    /// Grants are applied here and only here: this presenter applies one when
    /// its own [`ControlUi`] is asking, so a grant broadcast for another
    /// client's request leaves it a viewer. Releases always return it to
    /// viewer and release held input first.
    fn drain_control_events(&mut self) {
        let remotes: Vec<RemoteWindowId> = self.presenters.specs().map(|spec| spec.id).collect();
        let targets: Vec<(WindowId, RemoteWindowId)> = self
            .presenters
            .iter_mut()
            .map(|(window, spec, _presenter)| (window, spec.id))
            .collect();
        // Grants are applied after the per-presenter borrow ends, through the
        // same public entry point a caller uses, so "only its own request"
        // has exactly one implementation.
        let mut grants: Vec<(RemoteWindowId, u64)> = Vec::new();
        let mut presences: Vec<CursorPresence> = Vec::new();
        for (window, remote) in targets {
            let Some(presenter) = self.presenters.presenter_mut(window) else {
                continue;
            };
            while let Ok(message) = presenter.session.control_events.try_recv() {
                match message {
                    ControlMessage::ControlGranted { window, lease, .. } if window == remote => {
                        grants.push((remote, lease));
                    }
                    ControlMessage::CursorPresence(presence)
                        if u64::from(presence.window) == remote =>
                    {
                        presences.push(presence);
                    }
                    other => Self::apply_control_message(presenter, remote, other),
                }
            }
        }
        for (window, lease) in grants {
            self.apply_input_grant(window, lease);
        }
        // Presence is a map of its own, not presenter state: apply it once the
        // presenter borrows are over. A removal is resolved here too, so the
        // map and what is drawn cannot disagree.
        for presence in presences {
            self.cursors.update(presence);
        }
        // A release, refusal or pending request changes what the open menu
        // offers; republish the text from the control state.
        for remote in remotes {
            self.sync_control_overlay(remote);
        }
    }

    /// Apply one host control frame to the presenter that received it.
    ///
    /// Grants are not here: [`Self::drain_control_events`] collects them and
    /// goes through [`Self::apply_input_grant`], the one place that decides a
    /// grant answers this presenter's own request. The frame semantics
    /// themselves are shared with the single-window app
    /// ([`crate::v4::apply_control_event`]), so a release or refusal cannot
    /// mean one thing in a presenter and another in the one-window client.
    fn apply_control_message(
        presenter: &mut Presenter,
        remote: RemoteWindowId,
        message: ControlMessage,
    ) {
        // The helper acts only on a frame that names the presenter's own
        // window; the parameter keeps the call site explicit about whose frame
        // this is.
        debug_assert_eq!(remote, presenter.control.window());
        let commands = crate::v4::apply_control_event(&mut presenter.control, message);
        for command in commands {
            presenter.session.session.send_command(command);
        }
    }

    /// Whether presentation still has work: a bound presenter, or a planned or
    /// catalog-admitted window whose `Open` is waiting for the event-loop
    /// handler.
    ///
    /// A planned slot emptied by a user close is not work; otherwise closing
    /// the last window would never end the run. An admitted-but-unbound slot
    /// (a dead presenter re-announced, or an `Open` just returned) is work and
    /// keeps the loop alive until the handler realizes it.
    fn is_live(&self) -> bool {
        !self.presenters.is_empty() || !self.pending_opens.is_empty()
    }

    /// Tear down every presenter. Idempotent: a second call finds nothing.
    ///
    /// The native window is held across each presenter's drop: the presenter
    /// releases decoded pictures and destroys its surface on that window, so
    /// the window must outlive it.
    fn stop_all(&mut self) {
        for mut presenter in self.presenters.drain() {
            let window_keepalive = presenter.window.clone();
            Self::release_presenter_control(&mut presenter);
            // The app is leaving: the runtime is dropped after this returns, so
            // the driver must have written the queued releases first.
            presenter.session.session.wait_finished();
            drop(presenter);
            drop(window_keepalive);
        }
        self.last_redraw.clear();
        self.focus = FocusOwner::default();
        self.pending_opens.clear();
        self.overlay.control = None;
        self.control_menu_window = None;
        self.cursors = RemoteCursors::new();
    }

    /// Close one presenter, keeping every sibling.
    ///
    /// Order: stop the session, drop the presenter (pictures back, decoder,
    /// renderer/surface), then let the native window go last. A closed window
    /// that owned focus leaves no owner; no sibling is promoted.
    fn close_presenter(&mut self, window: WindowId, user_closed: bool) -> bool {
        let Some((spec, mut presenter)) = self.presenters.remove(window) else {
            return false;
        };
        if user_closed {
            // The slot stays as the plan's record, but a catalog replay must
            // not turn the user's close into a reopen.
            self.user_closed.insert(spec.id);
        }
        let window_keepalive = presenter.window.clone();
        self.clear_control_overlay_for(spec.id);
        if let Ok(remote) = u32::try_from(spec.id) {
            self.cursors.remove_window(remote);
        }
        Self::release_presenter_control(&mut presenter);
        // The last presenter's close is the app's exit: wait for its driver to
        // write the queued releases before the runtime is dropped. Closing one
        // window among siblings must not block the event loop, so that case
        // drains in the background.
        if !self.is_live() {
            presenter.session.session.wait_finished();
        }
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
/// [`MultiWindowApp::apply_actions`] realizes them with the event loop.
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
    /// The catalog closed this remote window. A report of a teardown that
    /// `apply_catalog` already performed: the slot and any presenter were
    /// removed before this action was returned, so applying it again is a
    /// no-op unless a presenter is still bound.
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

/// The `ControlRequest` a presented window may send, and its local id.
///
/// Presentation is the gate: a window this app does not present has no session
/// to ask through, so no request is produced even if its UI state said viewer.
/// Split out so the rule is testable without a native window.
pub(crate) fn control_request_for(
    presented: bool,
    control: &mut ControlUi,
) -> Option<(u64, ControlMessage)> {
    if !presented {
        return None;
    }
    let request_id = control.request_control()?;
    Some((
        request_id,
        ControlMessage::ControlRequest {
            window: control.window(),
        },
    ))
}

/// The commands one grant produces, in queue order.
///
/// A grant that answers this presenter's request is recorded locally and
/// nothing is written. A grant that does not is acknowledged (so the release
/// names a lease the session holds) and handed straight back with exactly one
/// `ControlReleased`. This is safe because the host unicasts a grant only to
/// the requester: another viewer of the window never receives it, so this can
/// only acknowledge this client's own abandoned request, not release somebody
/// else's lease.
pub(crate) fn grant_intent(control: &mut ControlUi, lease: u64) -> (bool, Vec<SessionCommand>) {
    let window = control.window();
    if control.granted(lease) {
        return (
            true,
            vec![SessionCommand::Control(ControlMessage::ControlGranted {
                window,
                controller_label: None,
                lease,
            })],
        );
    }

    let mut commands: Vec<SessionCommand> = control
        .acknowledge_grant(lease)
        .into_iter()
        .map(SessionCommand::Input)
        .collect();
    commands.push(SessionCommand::Control(ControlMessage::ControlGranted {
        window,
        controller_label: None,
        lease,
    }));
    commands.push(SessionCommand::Control(ControlMessage::ControlReleased {
        window,
        reason: CONTROL_RELEASE_RELEASED,
    }));
    (false, commands)
}

/// Queue a shutdown batch, then set the stop flag.
///
/// This ordering is the whole point: a driver that sees stop with nothing left
/// to read is allowed to end, and would drop the releases and `Finish` still
/// being queued. Split out so the order is testable without a live session.
pub(crate) fn queue_shutdown(
    commands: impl IntoIterator<Item = SessionCommand>,
    mut send: impl FnMut(SessionCommand) -> bool,
    stop: &AtomicBool,
) {
    for command in commands {
        let _ = send(command);
    }
    stop.store(true, Ordering::SeqCst);
}

/// Everything a closing presenter must queue, ending in `Finish`.
///
/// Key-ups and the `ControlReleased` come first on the same ordered queue, so
/// the driver drains them before it exits. The caller never aborts.
pub(crate) fn shutdown_commands(control: &mut ControlUi) -> Vec<SessionCommand> {
    let mut commands = release_commands(control);
    commands.push(SessionCommand::Finish);
    commands
}

/// The releases a control state needs when it stops addressing its window.
///
/// Held keys and buttons first, then one `ControlReleased`. No `Finish`: this
/// also runs when the presenter moves to another window but the session lives.
pub(crate) fn release_commands(control: &mut ControlUi) -> Vec<SessionCommand> {
    let window = control.window();
    let mut commands = Vec::new();
    if control.state() != ControlState::Viewer {
        for release in control.release_control() {
            commands.push(SessionCommand::Input(release));
        }
        commands.push(SessionCommand::Control(ControlMessage::ControlReleased {
            window,
            reason: CONTROL_RELEASE_RELEASED,
        }));
    }
    commands
}

/// A pointer position as millionths of the surface's width and height.
///
/// The wire's pointer coordinates are normalized so the same event means the
/// same point whatever the client's scale. A zero-sized (minimized) surface has
/// no coordinate space; it reports the origin rather than dividing by zero.
pub(crate) fn normalized_position(
    position: PhysicalPosition<f64>,
    window_size: (u32, u32),
    picture_size: (u32, u32),
) -> (u32, u32) {
    picture_coordinates((position.x, position.y), picture_size, window_size)
}

/// The wire button index for a winit mouse button, if this build sends it.
pub(crate) fn pointer_button(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(0),
        MouseButton::Middle => Some(1),
        MouseButton::Right => Some(2),
        MouseButton::Back => Some(3),
        MouseButton::Forward => Some(4),
        MouseButton::Other(other) => Some(other as u8),
    }
}

/// A scroll delta as the wire's axis and thousandths of a step.
///
/// winit reports lines for a wheel and pixels for a touchpad; the wire has one
/// unit for both. The dominant axis wins so a diagonal gesture is not split
/// into two events, and pixels are already the thousandths a line becomes.
pub(crate) fn wheel_delta(delta: &MouseScrollDelta) -> (bool, i32) {
    match delta {
        MouseScrollDelta::LineDelta(x, y) => {
            if x.abs() >= y.abs() && *x != 0.0 {
                (true, (x * 1000.0) as i32)
            } else {
                (false, (y * 1000.0) as i32)
            }
        }
        MouseScrollDelta::PixelDelta(position) => {
            if position.x.abs() >= position.y.abs() && position.x != 0.0 {
                (true, position.x.round() as i32)
            } else {
                (false, position.y.round() as i32)
            }
        }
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

/// Admit one window spec for presentation.
///
/// A bound id is refused so a replayed `Opened` cannot create a second
/// presenter. A slot that exists without a presenter (a dead presenter, or an
/// `Open` awaiting the event loop) is refreshed in place; a new id is appended.
/// Returns the spec to present, or `None` when the id is already bound.
pub(crate) fn admit_spec<P>(
    registry: &mut PresenterRegistry<P>,
    spec: WindowSpec,
) -> Option<WindowSpec> {
    if registry.window_for(spec.id).is_some() {
        return None;
    }
    match registry.spec_mut(spec.id) {
        Some(current) => *current = spec.clone(),
        None => {
            if !registry.add_spec(spec.clone()) {
                return None;
            }
        }
    }
    Some(spec)
}

/// Whether `spec` is the run's one audio owner.
///
/// The first presenter to ask (no owner named yet) is the owner; after that
/// only the same id is. This is the whole policy: one connection advertises
/// stereo and opens the sink, every sibling advertises `0`. Ownership is a
/// fixed id rather than "the first currently open window", so a sibling can
/// never take the mix over and start a second sink.
pub(crate) fn is_audio_owner(owner: Option<RemoteWindowId>, spec: RemoteWindowId) -> bool {
    owner.is_none_or(|owner| owner == spec)
}

/// Apply one catalog update to the planned slots, returning intent.
///
/// Pure: it touches only the registry's specs and takes no display, Vulkan
/// device or v4 client, so every routing rule is testable with a fake
/// presenter. A closed window's bound presenter is handed back for the caller
/// to stop and drop; an opened or changed window is only recorded, because
/// creating a native window needs the event loop the caller owns.
///
/// `Opened` is admitted by `mode` and refused when `user_closed` remembers that
/// id; `Changed` and `Closed` act on whatever slot the plan already has, so a
/// window selected at startup keeps receiving its changes regardless of how
/// later opens are admitted. `Primary` never affects presentation.
pub(crate) fn route_catalog<P>(
    registry: &mut PresenterRegistry<P>,
    mode: &CatalogMode,
    user_closed: &HashSet<RemoteWindowId>,
    update: CatalogUpdate,
) -> (Vec<AppAction>, Vec<(WindowId, P)>) {
    match update {
        CatalogUpdate::Opened(info) => {
            if !mode.admits(info.id) {
                tracing::debug!(window = info.id, "catalog window not selected");
                return (Vec::new(), Vec::new());
            }
            if user_closed.contains(&info.id) {
                tracing::debug!(
                    window = info.id,
                    "catalog replay for a window the user closed; not reopening it"
                );
                return (Vec::new(), Vec::new());
            }
            let Some(spec) = spec_from_info(&info) else {
                tracing::warn!(
                    window = info.id,
                    "refusing a catalog window with no picture"
                );
                return (Vec::new(), Vec::new());
            };
            let Some(spec) = admit_spec(registry, spec) else {
                tracing::debug!(window = info.id, "catalog window is already presented");
                return (Vec::new(), Vec::new());
            };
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
            // Title, focus and the other metadata a `WindowChanged` can carry
            // are not a picture change: only a different committed size asks
            // the spec (and the session's resubscribe) to move.
            if spec.width == picture.width && spec.height == picture.height {
                tracing::trace!(window = info.id, "catalog change without a new picture");
                return (Vec::new(), Vec::new());
            }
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

impl ApplicationHandler<CatalogEvent> for MultiWindowApp {
    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: CatalogEvent) {
        MultiWindowApp::user_event(self, event_loop, event);
    }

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

        // Input is per presenter, and the presenter decides from its own lease.
        // The chord and a viewer's other keys never reach the wire.
        if let Some(remote) = self.presenters.spec_for(id).map(|spec| spec.id) {
            self.route_input(id, remote, &event);
        }

        match decide(id, &event) {
            AppAction::Close(window) => {
                self.close_presenter(window, true);
                if !self.is_live() {
                    self.stop.store(true, Ordering::SeqCst);
                    event_loop.exit();
                }
            }
            AppAction::Redraw(window) => {
                // No presenter for this id: no placeholder, no session, nothing
                // to present. The live v4 path owns its own window only.
                let spec = self.presenters.spec_for(window).cloned();
                let Some(presenter) = self.presenters.presenter_mut(window) else {
                    return;
                };
                // Remote cursors are drawn in the picture's rectangle, over
                // the reconstructed frame. `draw` receives the hide toggle as
                // its one suppression point: the presence map keeps every
                // entry either way. The control menu is this presenter's own
                // overlay, drawn into the same scene at the window's top-left.
                let scale = presenter.window.scale_factor() as f32;
                let mut scene = nespaint::Scene::new();
                if let Some(spec) = spec
                    && let Ok(remote) = u32::try_from(spec.id)
                    && self.cursors.has_window(remote)
                {
                    let extent = presenter.window.inner_size();
                    let (x, y, width, height) =
                        picture_rect((spec.width, spec.height), (extent.width, extent.height));
                    let area = nespaint::Bounds::new(
                        (x / f64::from(scale)) as f32,
                        (y / f64::from(scale)) as f32,
                        (width / f64::from(scale)) as f32,
                        (height / f64::from(scale)) as f32,
                    );
                    self.cursors.draw(
                        remote,
                        area,
                        presenter.control.cursors_hidden(),
                        &mut presenter.paint.text,
                        scale,
                        &mut scene,
                    );
                }
                if presenter.control.overlay_open() {
                    let menu = presenter.control.control_menu_text();
                    draw_control_menu(&menu, scale, &mut presenter.paint.text, &mut scene);
                }
                let frame = if scene.primitives.is_empty() {
                    None
                } else {
                    Some((scene, scale))
                };
                presenter.paint.set_frame(frame);
                let overlay = Some(&mut presenter.paint as &mut dyn nesrecon::Overlay);
                if let Err(error) = presenter
                    .renderer
                    .render(&mut presenter.session.decode, overlay)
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

        // Lease and input frames arrive on each presenter's session; apply them
        // every turn so a grant becomes controller before the next key event.
        self.drain_control_events();

        // Send any coalesced pointer position whose rate window has elapsed.
        // Motion updates are recorded by the event handler, not sent there, so
        // a fast mouse cannot fill the ordered control queue.
        for (_window, _spec, presenter) in self.presenters.iter_mut() {
            Self::flush_presence(presenter, false);
        }

        // A presenter whose own stop is set has ended -- a host-side close, a
        // selection error, a dead connection. Close exactly those windows and
        // leave their siblings running; only an all-presenters stop exits.
        let ended = presenters_to_close(&mut self.presenters, |presenter| {
            presenter.stop.load(Ordering::Relaxed)
        });
        for window in ended {
            self.close_presenter(window, false);
        }
        if !self.is_live() {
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
    use crate::multi::input::presence_button_bit;
    use nesclient::v4::InputMessage;
    use nesprotocol::v4::control::{CaptureSources, WindowRole};
    use nesprotocol::v4::ids::WindowId as RemoteWindowId;
    use nesprotocol::v4::input::{KeyAction, PointerKind};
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

    /// A native `WindowId` resolves to exactly one slot, and that slot names
    /// the remote window and committed picture size input is addressed to.
    #[test]
    fn a_native_window_id_resolves_to_its_remote_id_and_picture_size() {
        let mut registry =
            PresenterRegistry::new(plan(vec![spec(7, 1280, 720), spec(8, 800, 600)]));
        registry
            .attach(7, winit_id(100), CountingPresenter::default())
            .expect("window 7 has a slot");
        registry
            .attach(8, winit_id(101), CountingPresenter::default())
            .expect("window 8 has a slot");

        let first = registry
            .spec_for(winit_id(100))
            .expect("the first native id resolves");
        assert_eq!((first.id, first.width, first.height), (7, 1280, 720));
        let second = registry
            .spec_for(winit_id(101))
            .expect("the second native id resolves");
        assert_eq!((second.id, second.width, second.height), (8, 800, 600));
        assert!(
            registry.spec_for(winit_id(999)).is_none(),
            "an unknown native id routes nowhere"
        );
    }

    /// A presenter that is not bound has no session to ask through: no
    /// `ControlRequest` is produced for a window this app does not present,
    /// even if a control UI for it said viewer. Once presented, exactly one
    /// request is generated per viewer state.
    #[tokio::test]
    async fn control_requests_are_only_sent_for_a_selected_window() {
        let mut control = ControlUi::new(7);

        assert!(
            control_request_for(false, &mut control).is_none(),
            "an unpresented window asks for nothing"
        );
        assert_eq!(
            control.state(),
            ControlState::Viewer,
            "the refused request left the presenter a viewer"
        );

        let (request_id, message) =
            control_request_for(true, &mut control).expect("a presented viewer may ask");
        assert_eq!(
            message,
            ControlMessage::ControlRequest { window: 7 },
            "the request names the remote window"
        );
        assert_eq!(control.state(), ControlState::Requesting { request_id });
        assert!(
            control_request_for(true, &mut control).is_none(),
            "a second request while one is in flight is not sent"
        );

        // The app entry point uses the same gate: a planned but unbound window
        // is not presented, so it asks for nothing.
        let ticket = nesclient::NestriTicket::new(
            iroh::EndpointAddr::from(iroh::SecretKey::generate().public()),
            "control-request-test".to_owned(),
        );
        let config = MultiConfig {
            ticket,
            codec: nesrecon::VideoCodec::H264,
            bitrate_kbps: 4_000,
        };
        let mut app = MultiWindowApp::new(
            plan(vec![spec(7, 1280, 720)]),
            config,
            CatalogMode::Only(HashSet::from([7])),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(
            app.request_control(7),
            None,
            "the planned window has no presenter yet"
        );
        assert!(
            !app.apply_input_grant(7, 9),
            "a grant for an unpresented window is not this presenter's"
        );
        assert!(!app.release_control(7), "there is nothing to release");
        assert_eq!(app.control_state(7), None);
        assert_eq!(app.input_mode, KeyMode::Logical, "logical is the default");
        assert!(
            app.overlay.control.is_none(),
            "a fresh app has no control menu text"
        );
    }

    /// The queue is filled before the stop flag is set. A driver that saw stop
    /// first could end on an empty queue and lose the `ControlReleased` and
    /// `Finish` behind it.
    #[test]
    fn a_close_queues_every_command_before_it_sets_stop() {
        let stop = AtomicBool::new(false);
        let commands = vec![
            SessionCommand::Control(ControlMessage::ControlReleased {
                window: 7,
                reason: CONTROL_RELEASE_RELEASED,
            }),
            SessionCommand::Finish,
        ];
        let mut seen = Vec::new();
        let mut stopped_when_sent = Vec::new();
        queue_shutdown(
            commands.clone(),
            |command| {
                stopped_when_sent.push(stop.load(Ordering::SeqCst));
                seen.push(command);
                true
            },
            &stop,
        );
        assert_eq!(seen, commands, "every close command is sent in order");
        assert!(
            stopped_when_sent.iter().all(|stopped| !stopped),
            "stop is not visible to the driver until the batch is queued"
        );
        assert!(
            stop.load(Ordering::SeqCst),
            "the close then stops the presenter"
        );
    }

    /// Closing a window queues its key-ups and `ControlReleased` before
    /// `Finish` on the one ordered channel, and the driver drains them before
    /// it ends. The caller never aborts.
    #[tokio::test]
    async fn a_window_close_releases_before_the_driver_finishes() {
        let mut control = ControlUi::new(7);
        control.request_control().expect("a viewer may ask");
        control.granted(3);
        let down = UiKeyEvent {
            logical: Some(winit::keyboard::Key::Character("a".into())),
            physical: Some(winit::keyboard::PhysicalKey::Code(
                winit::keyboard::KeyCode::KeyA,
            )),
            text: Some("a".into()),
            action: KeyAction::Down,
        };
        assert!(matches!(control.key(&down), InputRoute::Send(_)));

        let commands = shutdown_commands(&mut control);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for command in commands {
            tx.send(command).expect("the close queue is open");
        }
        drop(tx);

        let mut seen = Vec::new();
        while let Some(command) = rx.recv().await {
            seen.push(command);
        }

        assert_eq!(
            seen.last(),
            Some(&SessionCommand::Finish),
            "Finish is always last"
        );
        assert!(
            matches!(
                seen.first(),
                Some(SessionCommand::Input(nesclient::v4::InputMessage::Key(key)))
                    if key.action == KeyAction::Up && key.symbol == 'a' as u32
            ),
            "the held key is released before the driver ends"
        );
        let releases = seen
            .iter()
            .filter(|command| {
                matches!(
                    command,
                    SessionCommand::Control(ControlMessage::ControlReleased { window: 7, .. })
                )
            })
            .count();
        assert_eq!(releases, 1, "exactly one lease release is queued");
        assert_eq!(seen.len(), 3, "one key-up, one ControlReleased, one Finish");
    }

    /// A grant with no request in flight is acknowledged and handed back with
    /// exactly one `ControlReleased`; ignoring it would strand the host's
    /// lease until its idle timeout.
    #[test]
    fn a_grant_that_does_not_answer_our_request_is_released_exactly_once() {
        let mut control = ControlUi::new(7);

        let (accepted, commands) = grant_intent(&mut control, 11);

        assert!(!accepted, "a viewer never becomes controller this way");
        assert_eq!(control.state(), ControlState::Viewer);
        let granted = commands
            .iter()
            .filter(|command| {
                matches!(
                    command,
                    SessionCommand::Control(ControlMessage::ControlGranted {
                        window: 7,
                        lease: 11,
                        ..
                    })
                )
            })
            .count();
        assert_eq!(granted, 1, "the lease is recorded so the release names it");
        let released = commands
            .iter()
            .filter(|command| {
                matches!(
                    command,
                    SessionCommand::Control(ControlMessage::ControlReleased { window: 7, .. })
                )
            })
            .count();
        assert_eq!(released, 1, "exactly one release, not an ignored grant");

        // A grant that answers this presenter's request records the lease and
        // writes nothing at all.
        let mut ours = ControlUi::new(7);
        ours.request_control().expect("a viewer may ask");
        let (accepted, commands) = grant_intent(&mut ours, 12);
        assert!(accepted);
        assert_eq!(ours.state(), ControlState::Controller { lease: 12 });
        assert_eq!(commands.len(), 1);
        assert!(matches!(
            commands[0],
            SessionCommand::Control(ControlMessage::ControlGranted { lease: 12, .. })
        ));
    }

    /// Every presenter owns its own `ControlUi`, so a key from one window is
    /// mapped for that window's remote id and never for a sibling's.
    #[test]
    fn input_from_two_presenters_targets_their_own_windows() {
        let mut first = ControlUi::new(7);
        let mut second = ControlUi::new(8);
        first.request_control().expect("the first viewer may ask");
        first.granted(41);
        second.request_control().expect("the second viewer may ask");
        second.granted(42);

        let down = UiKeyEvent {
            logical: Some(winit::keyboard::Key::Character("a".into())),
            physical: Some(winit::keyboard::PhysicalKey::Code(
                winit::keyboard::KeyCode::KeyA,
            )),
            text: Some("a".into()),
            action: KeyAction::Down,
        };
        let InputRoute::Send(InputMessage::Key(first_key)) = first.key(&down) else {
            panic!("a controller's key is sent");
        };
        let InputRoute::Send(InputMessage::Key(second_key)) = second.key(&down) else {
            panic!("a controller's key is sent");
        };
        assert_eq!(first_key.window, 7, "the first key names its own window");
        assert_eq!(second_key.window, 8, "the second key names its own window");

        let InputRoute::Send(InputMessage::Pointer(first_motion)) =
            first.pointer_motion(400_000, 500_000)
        else {
            panic!("a controller's motion is sent");
        };
        let InputRoute::Send(InputMessage::Pointer(second_motion)) =
            second.pointer_motion(100_000, 200_000)
        else {
            panic!("a controller's motion is sent");
        };
        assert_eq!(first_motion.window, 7);
        assert_eq!(second_motion.window, 8);
    }

    /// A grant for window 7 changes window 7 only: window 8's own control
    /// state keeps its viewer default and drops its input.
    #[test]
    fn a_grant_on_one_window_leaves_the_other_a_viewer() {
        let mut granted_window = ControlUi::new(7);
        let mut other_window = ControlUi::new(8);
        granted_window
            .request_control()
            .expect("the first viewer may ask");

        let (accepted, commands) = grant_intent(&mut granted_window, 21);
        assert!(accepted);
        assert_eq!(
            granted_window.state(),
            ControlState::Controller { lease: 21 }
        );
        assert_eq!(
            other_window.state(),
            ControlState::Viewer,
            "a grant for one window never broadcasts to a sibling"
        );
        assert_eq!(other_window.lease(), None);
        assert!(
            !other_window.granted(21),
            "a grant that did not answer the sibling's request is not its lease"
        );
        assert!(
            commands.iter().all(|command| !matches!(
                command,
                SessionCommand::Control(ControlMessage::ControlGranted { window: 8, .. })
            )),
            "nothing names the other window"
        );
        let down = UiKeyEvent {
            logical: Some(winit::keyboard::Key::Character("a".into())),
            physical: Some(winit::keyboard::PhysicalKey::Code(
                winit::keyboard::KeyCode::KeyA,
            )),
            text: Some("a".into()),
            action: KeyAction::Down,
        };
        assert_eq!(
            other_window.key(&down),
            InputRoute::Dropped,
            "the sibling stays a viewer and captures nothing"
        );
    }

    /// One controller can hold leases on two windows at once. Giving one back
    /// releases only that window's held input and leaves the other driving.
    #[test]
    fn a_controller_can_hold_two_windows_with_independent_leases() {
        let mut first = ControlUi::new(7);
        let mut second = ControlUi::new(8);
        first.request_control().expect("the first viewer may ask");
        first.granted(51);
        second.request_control().expect("the second viewer may ask");
        second.granted(52);

        assert_eq!(first.lease(), Some(51));
        assert_eq!(second.lease(), Some(52));
        assert!(first.is_controller() && second.is_controller());

        let down = UiKeyEvent {
            logical: Some(winit::keyboard::Key::Character("a".into())),
            physical: Some(winit::keyboard::PhysicalKey::Code(
                winit::keyboard::KeyCode::KeyA,
            )),
            text: Some("a".into()),
            action: KeyAction::Down,
        };
        assert!(matches!(first.key(&down), InputRoute::Send(_)));
        assert!(matches!(second.key(&down), InputRoute::Send(_)));

        let releases = first.release_control();
        assert_eq!(first.state(), ControlState::Viewer);
        assert_eq!(first.lease(), None);
        assert_eq!(
            second.state(),
            ControlState::Controller { lease: 52 },
            "releasing one lease leaves the other in place"
        );
        assert!(
            releases.iter().all(|release| match release {
                InputMessage::Key(key) => key.window == 7,
                InputMessage::Pointer(pointer) => pointer.window == 7,
            }),
            "only the released window's held input comes back"
        );
        assert!(matches!(second.key(&down), InputRoute::Send(_)));
    }

    /// Pointer motion and a button drag are that presenter's own input. A
    /// viewer's identical drag is dropped and claims no lease.
    #[test]
    fn a_pointer_drag_on_one_window_does_not_claim_the_other() {
        let mut dragging = ControlUi::new(7);
        dragging
            .request_control()
            .expect("the first viewer may ask");
        dragging.granted(61);
        let mut other = ControlUi::new(8);

        let InputRoute::Send(InputMessage::Pointer(motion)) =
            dragging.pointer_motion(250_000, 750_000)
        else {
            panic!("the controller's motion is sent");
        };
        assert_eq!((motion.window, motion.kind), (7, PointerKind::Motion));
        let InputRoute::Send(InputMessage::Pointer(down)) = dragging.pointer_button(0, true) else {
            panic!("the controller's button is sent");
        };
        assert_eq!((down.window, down.kind), (7, PointerKind::ButtonDown));

        assert_eq!(
            other.pointer_motion(250_000, 750_000),
            InputRoute::Dropped,
            "a viewer's motion is presence only"
        );
        assert_eq!(
            other.pointer_button(0, true),
            InputRoute::Dropped,
            "a viewer's drag is never applied"
        );
        assert_eq!(other.state(), ControlState::Viewer);
        assert_eq!(other.lease(), None);
        assert_eq!(
            other.pointer(),
            (250_000, 750_000),
            "the viewer still knows where its pointer is"
        );

        let InputRoute::Send(InputMessage::Pointer(up)) = dragging.pointer_button(0, false) else {
            panic!("the controller's button-up is sent");
        };
        assert_eq!((up.window, up.kind), (7, PointerKind::ButtonUp));
    }

    /// A grant is applied to one presenter's control state only. The host
    /// unicasts it to the requester, so another viewer of the same window never
    /// sees it and never releases that lease; this pins the per-presenter
    /// isolation the app relies on.
    #[test]
    fn a_grant_is_scoped_to_the_presenter_that_receives_it() {
        let mut granted_presenter = ControlUi::new(7);
        let mut other_viewer = ControlUi::new(7);
        other_viewer.request_control().expect("a viewer may ask");

        let (accepted, commands) = grant_intent(&mut granted_presenter, 21);

        assert!(!accepted, "the presenting viewer did not ask");
        assert_eq!(
            commands
                .iter()
                .filter(|command| matches!(
                    command,
                    SessionCommand::Control(ControlMessage::ControlReleased { .. })
                ))
                .count(),
            1,
            "only the receiving presenter hands the lease back"
        );
        assert!(
            matches!(other_viewer.state(), ControlState::Requesting { .. }),
            "a different presenter's request is untouched"
        );
    }

    /// Pointer coordinates travel as normalized millionths, clamped to the
    /// picture; a minimized surface has no coordinate space.
    #[test]
    fn a_pointer_position_is_normalized_to_the_picture() {
        let size = (1280, 720);
        let picture = (1280, 720);
        assert_eq!(
            normalized_position(PhysicalPosition::new(640.0, 360.0), size, picture),
            (500_000, 500_000)
        );
        assert_eq!(
            normalized_position(PhysicalPosition::new(-10.0, 900.0), size, picture),
            (0, 1_000_000),
            "outside the picture is clamped, not wrapped"
        );
        assert_eq!(
            normalized_position(PhysicalPosition::new(320.0, 180.0), (0, 0), picture),
            (0, 0),
            "a minimized surface has no position"
        );
    }

    /// A 1080p picture in a taller window is letterboxed: a pointer in the bar
    /// clamps to the picture's edge, and the picture centre is not the window
    /// centre.
    #[test]
    fn a_letterboxed_window_maps_the_pointer_to_the_picture() {
        let picture = (1920, 1080);
        let window = (1920, 1440);
        assert_eq!(
            normalized_position(PhysicalPosition::new(960.0, 720.0), window, picture),
            (500_000, 500_000),
            "the picture's centre, not the window's"
        );
        assert_eq!(
            normalized_position(PhysicalPosition::new(960.0, 90.0), window, picture),
            (500_000, 0),
            "the top bar is the picture's top edge"
        );
        assert_eq!(
            normalized_position(PhysicalPosition::new(960.0, 1350.0), window, picture),
            (500_000, 1_000_000),
            "the bottom bar is the picture's bottom edge"
        );
    }

    /// The wire's button indices are the ones `nescope` injects: left, middle,
    /// right, then the side buttons.
    #[test]
    fn pointer_buttons_keep_their_wire_indices() {
        assert_eq!(pointer_button(MouseButton::Left), Some(0));
        assert_eq!(pointer_button(MouseButton::Middle), Some(1));
        assert_eq!(pointer_button(MouseButton::Right), Some(2));
        assert_eq!(pointer_button(MouseButton::Back), Some(3));
        assert_eq!(pointer_button(MouseButton::Forward), Some(4));
    }

    /// Presence reserves bit 7 for "left", so only buttons 0..=6 have a mask
    /// bit. A higher button still travels as input; it just cannot be shown.
    #[test]
    fn presence_buttons_stay_below_the_removal_bit() {
        assert_eq!(presence_button_bit(0), Some(0b0000_0001));
        assert_eq!(presence_button_bit(6), Some(0b0100_0000));
        assert_eq!(presence_button_bit(7), None);
        assert_eq!(presence_button_bit(255), None);
    }

    /// The per-presenter session config names the spec's committed picture, not a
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

        let session = config.presenter_config(&spec, true);

        assert_eq!(session.window_size, Some((1280, 720)));
        assert_eq!(session.window, Some(7));
        assert!(
            session.window_explicit,
            "a planned window is an explicit choice"
        );
        assert_eq!(session.codec, nesrecon::VideoCodec::H264);
        assert_eq!(session.bitrate_kbps, 4_000);
        assert!(
            session.audio_owner,
            "the owner's config must agree with its stereo profile"
        );
        assert!(
            !config.presenter_config(&spec, false).audio_owner,
            "a sibling's config names no audio"
        );
    }

    /// Exactly one presenter owns the mix. The first presenter to start claims
    /// it; every sibling afterwards is refused it, and a repeat for the owner
    /// stays true. That is the whole invariant that stops N sinks playing the
    /// same fan-out.
    #[test]
    fn exactly_one_presenter_is_the_audio_owner() {
        let mut owner = None;
        assert!(is_audio_owner(owner, 7), "the first presenter claims it");
        owner = Some(7);

        assert!(is_audio_owner(owner, 7), "the owner stays the owner");
        for sibling in [8, 9, 10] {
            assert!(
                !is_audio_owner(owner, sibling),
                "window {sibling} must not become a second owner"
            );
        }
        assert_eq!(
            [7, 8, 9]
                .iter()
                .filter(|&&id| is_audio_owner(Some(7), id))
                .count(),
            1,
            "exactly one presenter of the run is the owner"
        );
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
    fn an_opened_window_adds_one_spec_and_returns_open_when_all_is_selected() {
        let mut registry =
            PresenterRegistry::<CountingPresenter>::new(plan(vec![spec(2, 1280, 720)]));

        let (actions, removed) = route_catalog(
            &mut registry,
            &CatalogMode::All,
            &HashSet::new(),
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
            &HashSet::new(),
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
            &HashSet::new(),
            CatalogUpdate::Opened(catalog_info(7, 1024, 768)),
        );
        assert_eq!(opened, vec![AppAction::Open(spec(7, 1024, 768))]);
        assert_eq!(
            registry.specs().map(|spec| spec.id).collect::<Vec<_>>(),
            vec![2, 7]
        );
        registry
            .attach(7, winit_id(101), CountingPresenter::default())
            .expect("window 7 is admitted and has a slot");

        let (duplicate, _) = route_catalog(
            &mut registry,
            &only,
            &HashSet::new(),
            CatalogUpdate::Opened(catalog_info(7, 640, 480)),
        );
        assert!(
            duplicate.is_empty(),
            "a bound window is not appended or re-opened"
        );
        assert_eq!(registry.specs().filter(|spec| spec.id == 7).count(), 1);
        assert_eq!(
            registry.spec_mut(7),
            Some(&mut spec(7, 1024, 768)),
            "a bound duplicate does not rewrite the spec"
        );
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

        let (actions, removed) = route_catalog(
            &mut registry,
            &CatalogMode::All,
            &HashSet::new(),
            CatalogUpdate::Closed(2),
        );

        assert_eq!(actions, vec![AppAction::CloseRemote(2)]);
        assert_eq!(removed.len(), 1, "one presenter is handed back to stop");
        let (window, presenter) = removed.into_iter().next().unwrap();
        assert_eq!(window, winit_id(100), "the closed window is the right one");
        assert_eq!(presenter.redraws, 4);

        // The action is a report of a teardown that already happened: replaying
        // the same close changes nothing.
        let (again, removed_again) = route_catalog(
            &mut registry,
            &CatalogMode::All,
            &HashSet::new(),
            CatalogUpdate::Closed(2),
        );
        assert!(again.is_empty(), "CloseRemote is applied once");
        assert!(removed_again.is_empty(), "no presenter is taken twice");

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
            &HashSet::new(),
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
            &HashSet::new(),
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

    /// A `WindowChanged` that carries only title or focus metadata is not a
    /// picture change: no action, no spec write, no presenter work.
    #[test]
    fn a_change_without_a_new_picture_is_not_an_action() {
        let mut registry =
            PresenterRegistry::new(plan(vec![spec(2, 1280, 720), spec(7, 800, 600)]));
        registry
            .attach(7, winit_id(101), CountingPresenter::default())
            .expect("window 7 has a slot");

        let mut renamed = catalog_info(7, 800, 600);
        renamed.title = "a different title".to_owned();
        renamed.focused = true;

        let (actions, removed) = route_catalog(
            &mut registry,
            &CatalogMode::All,
            &HashSet::new(),
            CatalogUpdate::Changed(renamed),
        );

        assert!(
            actions.is_empty(),
            "metadata alone does not move the picture"
        );
        assert!(removed.is_empty(), "no presenter is touched");
        assert_eq!(
            registry.spec_mut(7),
            Some(&mut spec(7, 800, 600)),
            "the picture is exactly as it was"
        );
        assert!(
            !registry.presenter_mut(winit_id(101)).unwrap().stopped,
            "the presenter keeps its session"
        );
    }

    /// A presenter that died leaves its planned slot empty. The host
    /// re-announcing that window refreshes the old slot and asks for it to be
    /// opened again; it does not append a duplicate and does not stay lost.
    ///
    /// A user close is not a dead presenter: the id is remembered, so the same
    /// replay does not reopen it. Only a host `Closed` clears that memory, and
    /// then a genuinely new `Opened` is admitted again.
    #[test]
    fn a_reopened_window_re_admits_its_empty_slot() {
        let mut registry = PresenterRegistry::new(plan(vec![spec(2, 1280, 720)]));
        registry
            .attach(2, winit_id(100), CountingPresenter::default())
            .expect("window 2 has a slot");
        let (_, _presenter) = registry
            .remove(winit_id(100))
            .expect("the presenter is removed by a close");
        assert_eq!(registry.len(), 0, "the slot is empty, not gone");

        // Dead presenter, no user-close marker: the replay re-admits it.
        let (actions, removed) = route_catalog(
            &mut registry,
            &CatalogMode::Only(HashSet::from([2])),
            &HashSet::new(),
            CatalogUpdate::Opened(catalog_info(2, 1024, 768)),
        );

        assert_eq!(actions, vec![AppAction::Open(spec(2, 1024, 768))]);
        assert!(removed.is_empty());
        assert_eq!(
            registry.specs().map(|spec| spec.id).collect::<Vec<_>>(),
            vec![2],
            "the existing slot is reused, not appended"
        );
        assert_eq!(
            registry.spec_mut(2),
            Some(&mut spec(2, 1024, 768)),
            "the re-announced picture replaces the stale one"
        );

        // User close: the same replay must not resurrect the window.
        let user_closed = HashSet::from([2]);
        let (replay, removed) = route_catalog(
            &mut registry,
            &CatalogMode::Only(HashSet::from([2])),
            &user_closed,
            CatalogUpdate::Opened(catalog_info(2, 1024, 768)),
        );
        assert!(
            replay.is_empty(),
            "a catalog replay does not reopen a window the user closed"
        );
        assert!(removed.is_empty());

        // The host reports the close; the marker is gone. A later Opened is a
        // genuinely new window and is admitted.
        let (cleared, _) = route_catalog(
            &mut registry,
            &CatalogMode::Only(HashSet::from([2])),
            &HashSet::new(),
            CatalogUpdate::Closed(2),
        );
        assert_eq!(cleared, vec![AppAction::CloseRemote(2)]);
        let (reopened, _) = route_catalog(
            &mut registry,
            &CatalogMode::Only(HashSet::from([2])),
            &HashSet::new(),
            CatalogUpdate::Opened(catalog_info(2, 900, 600)),
        );
        assert_eq!(
            reopened,
            vec![AppAction::Open(spec(2, 900, 600))],
            "after the host's Closed, a new Opened is admitted again"
        );
    }

    /// `open_window` needs an event loop, so this exercises its pure path:
    /// admit the new id into the registry and bind exactly one fake presenter.
    /// A bound id is refused so a replayed `Opened` cannot build a second
    /// window.
    #[test]
    fn open_window_binds_one_presenter_for_the_new_id_and_leaves_siblings_untouched() {
        let mut registry = PresenterRegistry::new(plan(vec![spec(2, 1280, 720)]));
        registry
            .attach(
                2,
                winit_id(100),
                CountingPresenter {
                    redraws: 4,
                    stopped: false,
                },
            )
            .expect("window 2 has a slot");

        let admitted = admit_spec(&mut registry, spec(7, 1024, 768))
            .expect("a new id is admitted for opening");
        assert_eq!(admitted, spec(7, 1024, 768));
        registry
            .attach(
                admitted.id,
                winit_id(101),
                CountingPresenter {
                    redraws: 2,
                    stopped: false,
                },
            )
            .expect("window 7 binds one presenter");

        assert_eq!(registry.len(), 2, "one new presenter, one sibling");
        assert_eq!(registry.window_for(7), Some(winit_id(101)));
        assert_eq!(registry.spec_mut(7), Some(&mut spec(7, 1024, 768)));
        let sibling = registry
            .presenter_mut(winit_id(100))
            .expect("the sibling presenter is untouched");
        assert_eq!(sibling.redraws, 4);
        assert!(!sibling.stopped);

        assert!(
            admit_spec(&mut registry, spec(7, 640, 480)).is_none(),
            "a bound id is not admitted again, so no second window is built"
        );
        assert_eq!(
            registry.spec_mut(7),
            Some(&mut spec(7, 1024, 768)),
            "the refused re-open does not rewrite the live spec"
        );
        assert_eq!(registry.len(), 2);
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
            &HashSet::new(),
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
            &HashSet::new(),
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

    /// A `Lost`/`Closed` catalog is a recorded read end, not a presentation
    /// teardown: the planned specs, the bound-presenter count and every pending
    /// open are exactly as they were, and the app-level stop is untouched.
    ///
    /// This exercises the extracted handler, not a live loss: the live
    /// isolated-fault case stays BLOCKED in the acceptance record.
    #[tokio::test]
    async fn a_lost_or_closed_catalog_leaves_presenters_specs_and_pending_opens_unchanged() {
        let ticket = nesclient::NestriTicket::new(
            iroh::EndpointAddr::from(iroh::SecretKey::generate().public()),
            "catalog-end-test".to_owned(),
        );
        let config = MultiConfig {
            ticket,
            codec: nesrecon::VideoCodec::H264,
            bitrate_kbps: 4_000,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let mut app = MultiWindowApp::new(
            plan(vec![spec(2, 1280, 720)]),
            config,
            CatalogMode::Only(HashSet::from([2, 7])),
            stop.clone(),
        );
        // One admitted-but-unbound window makes the pending set non-empty, so
        // an accidental teardown is visible.
        assert_eq!(
            app.apply_catalog(CatalogUpdate::Opened(catalog_info(7, 1024, 768))),
            vec![AppAction::Open(spec(7, 1024, 768))]
        );
        assert!(app.pending_opens.contains(&7));

        let specs_before: Vec<WindowSpec> = app.presenters.specs().cloned().collect();
        let pending_before = app.pending_opens.clone();
        let bound_before = app.presenters.len();

        assert!(
            app.note_catalog_end(CatalogEvent::Lost("the catalog link dropped".to_owned())),
            "Lost is a catalog end"
        );
        assert_eq!(app.catalog_lost(), Some("the catalog link dropped"));
        assert_eq!(
            app.presenters.specs().cloned().collect::<Vec<_>>(),
            specs_before,
            "a lost catalog leaves every planned spec in place"
        );
        assert_eq!(
            app.presenters.len(),
            bound_before,
            "a lost catalog binds or unbinds no presenter"
        );
        assert_eq!(
            app.pending_opens, pending_before,
            "a lost catalog leaves a pending open pending"
        );
        assert!(
            !stop.load(Ordering::SeqCst),
            "no presenter or app stop is set"
        );
        assert!(
            app.is_live(),
            "the admitted window still keeps the app alive"
        );

        assert!(
            app.note_catalog_end(CatalogEvent::Closed),
            "Closed is a catalog end"
        );
        assert_eq!(
            app.catalog_lost(),
            Some("the v4 host closed the catalog connection")
        );
        assert_eq!(
            app.presenters.specs().cloned().collect::<Vec<_>>(),
            specs_before,
            "a closed catalog leaves every planned spec in place"
        );
        assert_eq!(app.presenters.len(), bound_before);
        assert_eq!(app.pending_opens, pending_before);
        assert!(!stop.load(Ordering::SeqCst));
        assert!(
            catalog_end_reason(&CatalogEvent::Update(CatalogUpdate::Primary(Some(2)))).is_none(),
            "an update is not a catalog end"
        );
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
            CatalogMode::Only(HashSet::from([2, 7])),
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
        assert!(
            app.is_live(),
            "an admitted window waiting for its presenter keeps the app alive"
        );
        assert!(
            app.pending_opens.contains(&7),
            "the Open is pending until apply_actions realizes it"
        );

        let ignored = app.apply_catalog(CatalogUpdate::Opened(catalog_info(8, 800, 600)));
        assert!(ignored.is_empty(), "Only([2, 7]) ignores window 8");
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
        assert!(
            app.apply_catalog(CatalogUpdate::Closed(7)).is_empty(),
            "a replayed catalog close is a no-op"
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
