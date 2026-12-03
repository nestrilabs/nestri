//! Mapping a layer-captured surface onto the window the catalog knows.
//!
//! The capture layer inside a game names a native surface — a `wl_surface`'s
//! protocol id, or an X11 window id — and the pid the kernel credentialed it
//! with. The compositor owns the catalog and the only bridge between the two
//! is this module: `(pid, key) -> WindowIdentity`.
//!
//! # Why the map is its own type
//!
//! Two things can happen in either order. A surface is announced while its
//! window is mapped (the common case), or a layer loads in a client before the
//! window it belongs to is catalogued (a slow first commit, a Steam launch).
//! The second case must not be lost: the announcement is kept pending and
//! consumed when the window opens. Keeping that state here, away from
//! `space.elements()` and Smithay, is what lets the ordering be tested without
//! a Wayland display.
//!
//! # Purity
//!
//! Nothing in this module imports Smithay. [`SurfaceFacts`] is the shape the
//! compositor derives from a mapped window, and [`resolve_in`] is the matching
//! rule applied to a set of them. `NescopeState` builds the facts and calls the
//! rule; the tests build the facts by hand.
//!
//! # Lifetime
//!
//! Pending keys belong to the process that announced them: when that process's
//! registry connection closes, [`LayerMap::forget_pid`] drops them all, because
//! a window cannot open in a process that is gone. The pending set is also
//! capped per process and overall, so a client that announces numbers rather
//! than surfaces cannot grow it without bound — a backstop, not the mechanism.

use std::collections::{HashMap, HashSet};

use nesprotocol::v4::control::CaptureSources;
use nesprotocol::v4::layer_ipc::{LayerFormat, LayerSurfaceKey, LayerSurfaceKind};

use crate::window_ipc::WindowIdentity;

/// What one catalogued window says about the surface a key could name.
///
/// A toplevel's identity is its root `wl_surface`'s object id, and the pid is
/// the credential pid of the client that owns it. An X11 window's identity is
/// its window id; its pid is the client the window manager recorded, which is
/// not the pid the registry message carries (XWayland is the Wayland client).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceFacts {
    /// The window this surface names.
    pub identity: WindowIdentity,
    /// Which namespace `id` is in.
    pub kind: LayerSurfaceKind,
    /// A `wl_surface` protocol id, or an X11 window id.
    pub id: u32,
    /// The credential pid of the surface's client, when the server knows it.
    pub pid: Option<u32>,
}

impl SurfaceFacts {
    /// Whether `key`, announced by `pid`, names this surface.
    ///
    /// A Wayland key must match both the protocol id and the credential pid:
    /// protocol ids are per-client, so the same number names a different
    /// surface in every process. An X11 window id is global to the X display,
    /// so the id alone names the window — the announcing pid is the layer's
    /// process, and XWayland's client pid need not equal it.
    pub fn matches(&self, pid: u32, key: LayerSurfaceKey) -> bool {
        if self.kind != key.kind || self.id != key.id {
            return false;
        }
        match key.kind {
            LayerSurfaceKind::Wayland => self.pid == Some(pid),
            LayerSurfaceKind::X11 => true,
        }
    }
}

/// The window `key`, announced by `pid`, names among the mapped windows.
///
/// `None` is a surface whose window is not catalogued (yet): the caller keeps
/// the key pending rather than attributing it to nothing.
pub fn resolve_in(
    pid: u32,
    key: LayerSurfaceKey,
    windows: impl IntoIterator<Item = SurfaceFacts>,
) -> Option<WindowIdentity> {
    windows
        .into_iter()
        .find(|window| window.matches(pid, key))
        .map(|window| window.identity)
}

/// The one source-composition rule: what the compositor can supply, plus
/// `LAYER` when a layer surface names the window and nothing overlays it.
///
/// Every writer of a record's sources — a commit, a hidden window, an export
/// failure, a layer retraction — composes with this, so no path can drop the
/// layer bit or resurrect it behind an overlay. Adding the bit never removes
/// `COMPOSITOR`: both are advertised while the compositor source is complete,
/// and the hub prefers it. A layer-only window is the case where the compositor
/// answered `NONE` (exclusive fullscreen, a SHM client) and the layer is the
/// only way to see it.
pub fn compose_sources(
    compositor: CaptureSources,
    has_layer: bool,
    has_overlays: bool,
) -> CaptureSources {
    if has_layer && !has_overlays {
        compositor | CaptureSources::LAYER
    } else {
        compositor
    }
}

/// The most announcements one process may have waiting for a window.
///
/// A capture layer names the surfaces it has, which is one per swapchain; eight
/// is far past a game's real count and small enough that a buggy client cannot
/// grow the map by announcing numbers. Past the cap the oldest announcement of
/// that process is dropped, because a newer one is the one still likely to
/// describe a live surface.
const MAX_PENDING_PER_PID: usize = 8;

/// The most announcements the whole map keeps waiting.
///
/// A backstop for the per-process cap: ten crashed-before-map layers are not a
/// leak worth defending against, a thousand are. Past it the oldest
/// announcement in the map is dropped, and the registry logs it at debug.
const MAX_PENDING: usize = 64;

/// `(pid, key) -> WindowIdentity`, the picture each surface's encoder
/// announced, plus the keys still waiting for a window.
///
/// Every method is idempotent: the registry may announce a surface again after
/// a remap, and an X11 client re-creates its window on a fullscreen
/// transition. A repeated `note` never publishes twice, and a repeated `forget`
/// is a no-op — the catalog emits `Changed` only when the source set actually
/// moves, so the caller does not have to dedupe.
///
/// A key is not a layer source until its encoder has announced a picture:
/// `Added` names a surface, but only `Format` says which codec and which
/// picture its frames carry. [`Self::has_layer`] is therefore false for a
/// surface that has been named but has not yet reported one, and a later
/// `Format` is what turns the bit on.
#[derive(Debug, Clone, Default)]
pub struct LayerMap {
    /// Announced but not matched: the key names a surface no catalogued window
    /// shows yet. A `Vec`, not a set, so the order announcements arrived in is
    /// the order `publish_opened` consumes them, and the cap can drop the
    /// oldest.
    pending: Vec<(u32, LayerSurfaceKey)>,
    /// Keys matched to the window that owns them.
    mapped: HashMap<(u32, LayerSurfaceKey), WindowIdentity>,
    /// The same mappings by window: the source decision asks a window whether
    /// *any* layer surface names it, not which one.
    by_window: HashMap<WindowIdentity, HashSet<(u32, LayerSurfaceKey)>>,
    /// The picture the encoder behind each surface produces. A key absent
    /// here has been named but has not announced what it produces, and cannot
    /// be advertised as a layer source.
    formats: HashMap<(u32, LayerSurfaceKey), LayerFormat>,
}

impl LayerMap {
    /// An empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an announcement.
    ///
    /// Returns the window the key is already matched to, if it is matched.
    /// `None` means the key is pending: either it was just recorded, or it was
    /// already waiting — the caller learns nothing from the difference, and
    /// nothing it would do differs.
    pub fn note(&mut self, pid: u32, key: LayerSurfaceKey) -> Option<WindowIdentity> {
        if let Some(identity) = self.mapped.get(&(pid, key)) {
            return Some(identity.clone());
        }
        if self.pending.iter().any(|(p, k)| *p == pid && *k == key) {
            return None;
        }
        self.remember_pending(pid, key);
        None
    }

    /// Add a pending announcement, dropping the oldest if a cap is reached.
    ///
    /// A process that exits before its window opens can never have its keys
    /// consumed, so the registry's `PeerGone` is what normally empties them.
    /// These caps are the backstop for a peer that is never reaped or a client
    /// that announces numbers rather than surfaces: bounded, oldest-first, and
    /// logged rather than silent.
    fn remember_pending(&mut self, pid: u32, key: LayerSurfaceKey) {
        if self.pending.len() >= MAX_PENDING
            && let Some(dropped) = self.pending.first().copied()
        {
            tracing::debug!(
                dropped_pid = dropped.0,
                dropped_key = ?dropped.1,
                "layer registry — the pending set is full; dropping the oldest announcement"
            );
            self.pending.remove(0);
        }
        let own = self.pending.iter().filter(|(p, _)| *p == pid).count();
        if own >= MAX_PENDING_PER_PID
            && let Some(index) = self.pending.iter().position(|(p, _)| *p == pid)
        {
            let dropped = self.pending.remove(index);
            tracing::debug!(
                dropped_key = ?dropped.1,
                pid,
                "layer registry — too many pending announcements from one process; dropping the oldest"
            );
        }
        self.pending.push((pid, key));
    }

    /// Match `key` to the window that names it.
    ///
    /// Returns the identity when this is the key's first mapping, so the caller
    /// publishes the layer source and the `LayerStream` exactly once; `None`
    /// when the key already named that window. A key that was pending stops
    /// being pending: the announcement has found its window.
    pub fn resolve(
        &mut self,
        pid: u32,
        key: LayerSurfaceKey,
        identity: &WindowIdentity,
    ) -> Option<WindowIdentity> {
        self.pending.retain(|(p, k)| !(*p == pid && *k == key));

        if let Some(previous) = self.mapped.get(&(pid, key)) {
            if previous == identity {
                return None;
            }
            // A key that moves between windows must not be left in the old
            // window's set, or that window would keep `LAYER` for a surface it
            // no longer owns.
            if let Some(keys) = self.by_window.get_mut(previous) {
                keys.remove(&(pid, key));
                if keys.is_empty() {
                    self.by_window.remove(previous);
                }
            }
        }

        self.mapped.insert((pid, key), identity.clone());
        self.by_window
            .entry(identity.clone())
            .or_default()
            .insert((pid, key));
        Some(identity.clone())
    }

    /// Record the picture the surface's encoder announced.
    ///
    /// Only a surface this map already knows — pending or matched — can report
    /// one: an encoder message for a surface nobody announced is a datagram out
    /// of order or a sender inventing a surface, and accepting it would create
    /// a binding nothing owns. Returns whether the picture changed; a layer that
    /// re-inits with the same picture is not a change, and one that re-inits
    /// with another replaces the old — the frames on the wire now belong to the
    /// new stream.
    pub fn set_format(&mut self, pid: u32, key: LayerSurfaceKey, format: LayerFormat) -> bool {
        let known = self.mapped.contains_key(&(pid, key))
            || self.pending.iter().any(|(p, k)| *p == pid && *k == key);
        if !known {
            return false;
        }
        match self.formats.insert((pid, key), format) {
            Some(previous) => previous != format,
            None => true,
        }
    }

    /// The window a key is matched to, when it is matched.
    ///
    /// A pending key names no window yet; the caller keeps the format and the
    /// key until the window opens.
    pub fn identity_for(&self, pid: u32, key: LayerSurfaceKey) -> Option<WindowIdentity> {
        self.mapped.get(&(pid, key)).cloned()
    }

    /// The process and the picture a window's layer binding carries.
    ///
    /// `None` when no surface naming the window has announced a picture yet:
    /// there is nothing to put on a `LayerStream`, and the window must not be
    /// advertised as a layer source. The pid and the format come from the same
    /// key, so the binding never pairs one surface's process with another's
    /// picture.
    pub fn layer_binding(&self, identity: &WindowIdentity) -> Option<(u32, LayerFormat)> {
        // Deterministic when more than one key names the window: sorted by
        // pid, then the key's own fields, so the binding does not depend on
        // hash iteration order.
        let mut keys: Vec<(u32, LayerSurfaceKey)> =
            self.by_window.get(identity)?.iter().copied().collect();
        keys.sort_unstable_by_key(|(pid, key)| (*pid, key.kind as u8, key.id));
        keys.into_iter()
            .find_map(|(pid, key)| self.formats.get(&(pid, key)).map(|format| (pid, *format)))
    }

    /// Consume a pending key for the window that just opened.
    ///
    /// `publish_opened` knows the window, not the `(pid, key)` pair, so the
    /// window is handed in and the key is matched to it: the pending entry is
    /// dropped and the identity returned. A key that was never pending — never
    /// announced, or already matched — returns `None`, so a window that opens
    /// twice cannot publish its layer twice.
    pub fn take_resolved(
        &mut self,
        pid: u32,
        key: LayerSurfaceKey,
        identity: &WindowIdentity,
    ) -> Option<WindowIdentity> {
        if !self.pending.iter().any(|(p, k)| *p == pid && *k == key) {
            return None;
        }
        self.resolve(pid, key, identity)
    }

    /// Drop a key, pending or matched.
    ///
    /// Returns the window it was matched to, so the caller can recompute that
    /// window's sources and tell the hub the layer is gone. A key that never
    /// found its window returns `None`: there is nothing to retract.
    pub fn forget(&mut self, pid: u32, key: LayerSurfaceKey) -> Option<WindowIdentity> {
        self.pending.retain(|(p, k)| !(*p == pid && *k == key));
        self.formats.remove(&(pid, key));
        let identity = self.mapped.remove(&(pid, key))?;
        if let Some(keys) = self.by_window.get_mut(&identity) {
            keys.remove(&(pid, key));
            if keys.is_empty() {
                self.by_window.remove(&identity);
            }
        }
        Some(identity)
    }

    /// Every key a process announced, dropped at once when its connection
    /// closes.
    ///
    /// A pending key can never resolve once the process is gone — its window
    /// cannot open — and a mapped one names a window whose layer frames have
    /// stopped. Returns the windows that lost a key, so the caller can
    /// recompute each record and retract the ones that lost their last.
    pub fn forget_pid(&mut self, pid: u32) -> Vec<WindowIdentity> {
        self.pending.retain(|(p, _)| *p != pid);
        self.formats.retain(|(p, _), _| *p != pid);

        let keys: Vec<(u32, LayerSurfaceKey)> = self
            .mapped
            .keys()
            .filter(|(p, _)| *p == pid)
            .copied()
            .collect();
        let mut windows = Vec::new();
        for (pid, key) in keys {
            if let Some(identity) = self.mapped.remove(&(pid, key)) {
                if let Some(entries) = self.by_window.get_mut(&identity) {
                    entries.remove(&(pid, key));
                    if entries.is_empty() {
                        self.by_window.remove(&identity);
                    }
                }
                if !windows.contains(&identity) {
                    windows.push(identity);
                }
            }
        }
        windows
    }

    /// Every announcement still waiting for its window.
    ///
    /// Read by the tests. Production consumes pending keys through
    /// [`Self::pending_naming`] and [`Self::take_resolved`], which is why this
    /// one is not called outside them.
    #[allow(dead_code)]
    pub fn pending(&self) -> impl Iterator<Item = (u32, LayerSurfaceKey)> + '_ {
        self.pending.iter().copied()
    }

    /// The pending announcements that name `facts`' surface.
    ///
    /// `publish_opened` starts here: a window's own surface is the only thing
    /// that can consume a key that arrived before it was mapped.
    pub fn pending_naming(&self, facts: &SurfaceFacts) -> Vec<(u32, LayerSurfaceKey)> {
        self.pending
            .iter()
            .copied()
            .filter(|(pid, key)| facts.matches(*pid, *key))
            .collect()
    }

    /// Whether any layer surface naming this window has announced the picture
    /// its encoder produces.
    ///
    /// A named surface with no picture yet is not a source: the hub has no
    /// codec to register and no `LayerStream` could carry an honest format.
    /// The answer therefore requires both a key and a format for that key.
    pub fn has_layer(&self, identity: &WindowIdentity) -> bool {
        self.by_window
            .get(identity)
            .is_some_and(|keys| keys.iter().any(|key| self.formats.contains_key(key)))
    }

    /// Forget every key of a window that left the catalog.
    ///
    /// Returns whether the window had any. The catalog's `Closed` is what tells
    /// the hub the window is gone, so no `LayerGone` is sent for this: the id
    /// has been retired and would name nothing.
    pub fn forget_window(&mut self, identity: &WindowIdentity) -> bool {
        let Some(keys) = self.by_window.remove(identity) else {
            return false;
        };
        for (pid, key) in keys {
            self.mapped.remove(&(pid, key));
            self.formats.remove(&(pid, key));
            self.pending.retain(|(p, k)| !(*p == pid && *k == key));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window_ipc::{SurfaceNode, WindowFacts, meta_from_facts};
    use smithay::reexports::wayland_server::backend::ObjectId;

    fn wayland_key(id: u32) -> LayerSurfaceKey {
        LayerSurfaceKey {
            kind: LayerSurfaceKind::Wayland,
            id,
        }
    }

    fn x11_key(id: u32) -> LayerSurfaceKey {
        LayerSurfaceKey {
            kind: LayerSurfaceKind::X11,
            id,
        }
    }

    /// A picture an encoder announced in these tests.
    fn format(width: u32, height: u32, fps: u16) -> LayerFormat {
        LayerFormat {
            codec_id: nesprotocol::v4::codec::CODEC_ID_H264,
            width,
            height,
            fps,
            bit_depth: 8,
            chroma: 0,
        }
    }

    /// `ObjectId` has no public constructor from a number, and a test has no
    /// client to create one from. The null id is a real `ObjectId` and is all
    /// the map needs: it compares identities, it never asks what is behind one.
    fn wayland_identity() -> WindowIdentity {
        WindowIdentity::Wayland(ObjectId::null())
    }

    /// A layer loads in a client before the window it belongs to is mapped.
    /// The announcement must not be lost, and must be consumed exactly once
    /// when the window opens.
    #[test]
    fn a_key_that_arrives_before_its_window_is_pending() {
        let mut map = LayerMap::new();

        assert_eq!(
            map.note(4242, wayland_key(7)),
            None,
            "no catalogued window names surface 7 yet"
        );
        assert_eq!(
            map.pending().collect::<Vec<_>>(),
            vec![(4242, wayland_key(7))],
            "the announcement waits for its window"
        );
        assert_eq!(
            map.note(4242, wayland_key(7)),
            None,
            "a repeated announcement is still pending"
        );
        assert_eq!(map.pending().count(), 1, "and is not duplicated");

        let identity = wayland_identity();
        assert_eq!(
            map.take_resolved(4242, wayland_key(7), &identity),
            Some(identity.clone()),
            "the window opening consumes the pending key"
        );
        assert_eq!(map.pending().count(), 0, "nothing is left waiting");
        assert!(
            !map.has_layer(&identity),
            "a named surface with no announced picture is not a source"
        );
        assert!(map.set_format(4242, wayland_key(7), format(1920, 1080, 60)));
        assert!(map.has_layer(&identity));
        assert_eq!(
            map.take_resolved(4242, wayland_key(7), &identity),
            None,
            "a key is consumed exactly once"
        );
    }

    /// A Wayland key names a surface by protocol id *and* by the process that
    /// owns the connection: protocol ids are per-client.
    #[test]
    fn a_wayland_key_resolves_to_the_matching_pid_and_surface() {
        let identity = wayland_identity();
        let x11_window = SurfaceFacts {
            identity: WindowIdentity::X11(0x0400_0007),
            kind: LayerSurfaceKind::X11,
            id: 0x0400_0007,
            pid: Some(900),
        };
        let wayland_window = SurfaceFacts {
            identity: identity.clone(),
            kind: LayerSurfaceKind::Wayland,
            id: 7,
            pid: Some(900),
        };
        let windows = || [x11_window.clone(), wayland_window.clone()];

        assert_eq!(
            resolve_in(900, wayland_key(7), windows()),
            Some(identity.clone()),
            "the surface id and the client pid both name this window"
        );
        assert_eq!(
            resolve_in(901, wayland_key(7), windows()),
            None,
            "the same protocol id in another process is another surface"
        );
        assert_eq!(
            resolve_in(900, wayland_key(8), windows()),
            None,
            "the same process on another surface is another window"
        );
        assert_eq!(
            resolve_in(900, wayland_key(0x0400_0007), windows()),
            None,
            "a Wayland key never matches an X11 window that carries the number"
        );
    }

    /// An X11 window id is global to the display, so it names the window on its
    /// own; the announcing pid is the layer's process and not XWayland's.
    #[test]
    fn an_x11_key_resolves_by_window_id() {
        let identity = WindowIdentity::X11(0x2a);
        let window = SurfaceFacts {
            identity: identity.clone(),
            kind: LayerSurfaceKind::X11,
            id: 0x2a,
            pid: Some(5000),
        };

        assert_eq!(
            resolve_in(4242, x11_key(0x2a), [window.clone()]),
            Some(identity.clone()),
            "the window id alone names the window"
        );
        assert_eq!(resolve_in(4242, x11_key(0x2b), [window.clone()]), None);
        assert_eq!(
            resolve_in(4242, wayland_key(0x2a), [window]),
            None,
            "a Wayland key with the same number is another namespace"
        );
    }

    /// A surface destroyed while its window stays mapped removes `LAYER` and
    /// leaves the compositor source it had.
    #[test]
    fn a_destroyed_surface_clears_layer_and_keeps_compositor() {
        let mut map = LayerMap::new();
        let identity = WindowIdentity::X11(0x2a);

        assert_eq!(map.note(4242, x11_key(0x2a)), None);
        assert_eq!(
            map.resolve(4242, x11_key(0x2a), &identity),
            Some(identity.clone())
        );
        assert!(map.set_format(4242, x11_key(0x2a), format(1920, 1080, 60)));
        assert_eq!(
            compose_sources(CaptureSources::COMPOSITOR, map.has_layer(&identity), false),
            CaptureSources::COMPOSITOR | CaptureSources::LAYER,
            "a layer-backed window advertises both"
        );

        assert_eq!(
            map.forget(4242, x11_key(0x2a)),
            Some(identity.clone()),
            "the destroyed surface names the window it was attributed to"
        );
        assert!(!map.has_layer(&identity));
        assert_eq!(
            compose_sources(CaptureSources::COMPOSITOR, map.has_layer(&identity), false),
            CaptureSources::COMPOSITOR,
            "the window keeps the compositor source; only the layer bit moves"
        );
        assert_eq!(
            map.forget(4242, x11_key(0x2a)),
            None,
            "forgetting a key twice is a no-op"
        );
    }

    /// A popup is a second surface tree the layer's main swapchain cannot
    /// contain, so a window with a mapped popup must never be moved onto the
    /// layer path. Its compositor source is unaffected.
    #[test]
    fn a_window_with_a_popup_keeps_compositor() {
        let facts = WindowFacts {
            size: Some((1280, 720)),
            popups: vec![SurfaceNode {
                mapped: true,
                children: Vec::new(),
            }],
            ..WindowFacts::default()
        };
        let meta = meta_from_facts(&facts, (1920, 1080), false);
        assert!(meta.has_overlays, "a mapped popup is an overlay");

        // The production rule, with a layer surface naming this window: the
        // popup keeps it off that path, because the layer's frames would show a
        // window missing its menu.
        let advertised = compose_sources(CaptureSources::COMPOSITOR, true, meta.has_overlays);
        assert_eq!(
            advertised,
            CaptureSources::COMPOSITOR,
            "the compositor source is what a popup leaves"
        );
        assert!(
            !advertised.contains(CaptureSources::LAYER),
            "a popup must not be advertised as a layer stream"
        );
    }

    /// A compositor source that is `NONE` is exactly the case the layer exists
    /// for: an exclusive-fullscreen or SHM client whose swapchain the layer
    /// reads directly.
    #[test]
    fn a_window_with_only_a_layer_advertises_layer() {
        assert_eq!(
            compose_sources(CaptureSources::NONE, true, false),
            CaptureSources::LAYER,
            "the layer is the only source a window without a compositor buffer has"
        );
        assert!(
            compose_sources(CaptureSources::NONE, false, false).is_empty(),
            "without either, the window has no source"
        );
    }

    /// The four cases every writer of a record relies on. One rule, so a layer
    /// cannot survive an overlay and cannot be dropped by an empty compositor.
    #[test]
    fn the_composition_rule_covers_every_combination() {
        assert_eq!(
            compose_sources(CaptureSources::NONE, true, false),
            CaptureSources::LAYER
        );
        assert_eq!(
            compose_sources(CaptureSources::NONE, true, true),
            CaptureSources::NONE,
            "an overlay suppresses the layer even with no compositor source"
        );
        assert_eq!(
            compose_sources(CaptureSources::COMPOSITOR, true, false),
            CaptureSources::COMPOSITOR | CaptureSources::LAYER
        );
        assert_eq!(
            compose_sources(CaptureSources::COMPOSITOR, true, true),
            CaptureSources::COMPOSITOR,
            "a popup keeps the compositor source and drops the layer"
        );
    }

    /// A process that exits before its window opens leaves nothing behind: its
    /// pending announcements cannot resolve and its mappings name a window whose
    /// frames have stopped.
    #[test]
    fn a_dead_peer_pending_key_is_reclaimed() {
        let mut map = LayerMap::new();

        assert_eq!(map.note(4242, wayland_key(7)), None);
        assert_eq!(map.note(4242, x11_key(0x2a)), None);
        assert_eq!(map.note(5150, wayland_key(8)), None);

        assert_eq!(
            map.forget_pid(4242),
            Vec::new(),
            "nothing was mapped yet, so no window's record moves"
        );
        assert_eq!(
            map.pending().collect::<Vec<_>>(),
            vec![(5150, wayland_key(8))],
            "only the live process's announcement is left"
        );

        // A mapped key goes with the same message, and names its window so the
        // caller can retract the layer bit.
        assert_eq!(map.note(9000, x11_key(0x2b)), None);
        assert_eq!(
            map.resolve(9000, x11_key(0x2b), &WindowIdentity::X11(0x2b)),
            Some(WindowIdentity::X11(0x2b))
        );
        assert_eq!(
            map.forget_pid(9000),
            vec![WindowIdentity::X11(0x2b)],
            "the window the dead process named is reported once"
        );
        assert!(!map.has_layer(&WindowIdentity::X11(0x2b)));
        assert_eq!(
            map.forget_pid(9000),
            Vec::new(),
            "a second peer-gone is a no-op"
        );
    }

    /// The backstop: a process that announces numbers instead of surfaces
    /// cannot grow the pending set without bound.
    #[test]
    fn a_flood_of_announcements_is_bounded() {
        let mut map = LayerMap::new();
        for id in 1..=(MAX_PENDING_PER_PID as u32 + 4) {
            assert_eq!(map.note(4242, wayland_key(id)), None);
        }
        assert_eq!(
            map.pending().count(),
            MAX_PENDING_PER_PID,
            "one process cannot hold more than its cap"
        );
        assert!(
            map.pending().all(|(pid, _)| pid == 4242),
            "the cap drops that process's oldest, not another's"
        );

        for pid in 1..=(MAX_PENDING as u32 + 4) {
            map.note(pid, wayland_key(7));
        }
        assert!(
            map.pending().count() <= MAX_PENDING,
            "the map as a whole stays bounded"
        );
    }
}
