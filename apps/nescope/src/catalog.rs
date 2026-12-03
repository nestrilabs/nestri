//! The window catalog: identity, metadata and capture sources, and nothing else.
//!
//! This module is pure state. It holds no `Window`, no `wl_surface` and no IPC
//! socket; a [`WindowKey`] is whatever the caller already uses to name a window
//! inside its own bookkeeping, and the [`WindowId`] it maps to is the only
//! identity that travels on the wire.
//!
//! Two rules make the rest of 2B work:
//!
//! - an id is allocated once, starts at 1, and is never reused — a client keeps
//!   the last picture it saw for an id, so reusing one would silently change
//!   what it is looking at;
//! - `sources` starts at [`CaptureSources::NONE`] and only changes when the
//!   capture side says it can, because a window whose buffer is not usable
//!   still belongs in the catalog.
//!
//! Every mutating call returns the [`CatalogChange`]s it produced instead of
//! calling a sink: the catalog does not know who is listening, and a caller
//! that has nowhere to send them simply drops the return value. Nothing is
//! emitted for a call that changed nothing, so "no news" and "no change" are
//! the same thing and a client is never woken for a repeat.

use std::collections::{BTreeMap, HashMap};

use nesprotocol::v4::control::{CaptureSources, WindowInfo, WindowRole};
use nesprotocol::v4::ids::WindowId;

/// The first id the catalog hands out.
///
/// Zero is not an id: `WindowInfo::id` is "never zero" on the wire, and a
/// default-initialised field must not look like a window.
const FIRST_WINDOW_ID: WindowId = 1;

/// A window as the caller names it.
///
/// Not a `WindowId`: nescope owns the `wl_surface`, the toplevel and the
/// lifetime rules, and the catalog must not learn any of that. The caller
/// chooses a key that is stable for as long as the window is in the catalog.
pub type WindowKey = u64;

/// The metadata a caller reports for a window, independent of its identity.
///
/// Split from [`WindowInfo`] so that a caller cannot invent or change an id,
/// and so that a metadata update cannot accidentally drop the `sources` the
/// capture side reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowMeta {
    /// The window's title, as UTF-8. May be empty before the first frame.
    pub title: String,
    /// The application id, when the host has one.
    pub app_id: Option<String>,
    /// The window's role.
    pub role: WindowRole,
    /// The window's logical width in pixels.
    pub width: u32,
    /// The window's logical height in pixels.
    pub height: u32,
    /// Whether the window currently has focus.
    pub focused: bool,
    /// Whether the window is fullscreen.
    pub fullscreen: bool,
    /// Whether the window has subsurfaces, popups or a separate GUI tree.
    pub has_overlays: bool,
}

impl Default for WindowMeta {
    /// Every field empty, role [`WindowRole::Regular`] — the record a caller
    /// fills in with `..WindowMeta::default()`.
    fn default() -> Self {
        Self {
            title: String::new(),
            app_id: None,
            role: WindowRole::Regular,
            width: 0,
            height: 0,
            focused: false,
            fullscreen: false,
            has_overlays: false,
        }
    }
}

/// One thing that happened to the catalog, in the order it happened.
///
/// These map one-to-one onto the v4 control messages, so the IPC layer is a
/// direct translation and not a second state machine. `Opened` and `Changed`
/// carry the whole record: a client that missed an earlier `Changed` is still
/// correct after the next one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogChange {
    /// A window entered the catalog, with the id it was given.
    Opened(WindowInfo),
    /// A catalogued window's metadata or sources changed.
    Changed(WindowInfo),
    /// A window left the catalog. Its id is retired.
    Closed(WindowId),
    /// The primary hint moved to this window, or was cleared with `None`.
    PrimaryChanged(Option<WindowId>),
}

/// The catalog itself: id allocation, key mapping, entries and the hint.
#[derive(Debug, Clone)]
pub struct WindowCatalogState {
    /// The id the next `opened` hands out. Monotonic; never reused.
    next_id: WindowId,
    /// The current primary hint. At most one entry has `primary == true`.
    primary: Option<WindowId>,
    /// The caller's key → the id it was given.
    by_key: HashMap<WindowKey, WindowId>,
    /// Entries by id, in id order, so `entries()` is deterministic.
    entries: BTreeMap<WindowId, WindowInfo>,
}

impl Default for WindowCatalogState {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowCatalogState {
    /// An empty catalog whose first window will be id 1.
    pub fn new() -> Self {
        Self {
            next_id: FIRST_WINDOW_ID,
            primary: None,
            by_key: HashMap::new(),
            entries: BTreeMap::new(),
        }
    }

    /// Catalogue a window the catalog has not seen, emitting `Opened`.
    ///
    /// The new entry starts with [`CaptureSources::NONE`]: opening a window is
    /// not the same fact as having a usable buffer for it, and the capture side
    /// says so later with [`set_sources`](Self::set_sources). `primary` states
    /// whether this window is the host's primary candidate; if it is, the hint
    /// moves here and `PrimaryChanged` follows the `Opened`.
    ///
    /// A key that is already catalogued is a caller bug — the window has an id
    /// already — and is ignored: minting a second id for one window is the one
    /// mistake this module exists to prevent.
    pub fn opened(
        &mut self,
        key: WindowKey,
        meta: WindowMeta,
        primary: bool,
    ) -> Vec<CatalogChange> {
        if self.by_key.contains_key(&key) {
            return Vec::new();
        }

        let id = self.next_id;
        // A session cannot exhaust 2^64-1 windows; if it somehow does, wrapping
        // would reuse ids, so this is the one place a hard stop is correct.
        self.next_id = id
            .checked_add(1)
            .expect("window id space exhausted: ids cannot be reused");

        self.by_key.insert(key, id);
        let info = WindowInfo {
            id,
            title: meta.title,
            app_id: meta.app_id,
            role: meta.role,
            width: meta.width,
            height: meta.height,
            focused: meta.focused,
            fullscreen: meta.fullscreen,
            primary,
            sources: CaptureSources::NONE,
            has_overlays: meta.has_overlays,
        };
        self.entries.insert(id, info.clone());

        let mut changes = Vec::with_capacity(2);
        changes.push(CatalogChange::Opened(info));
        if primary && self.primary != Some(id) {
            self.move_primary(Some(id));
            changes.push(CatalogChange::PrimaryChanged(Some(id)));
        }
        changes
    }

    /// Update a catalogued window in place, emitting `Changed` only if the
    /// record actually differs.
    ///
    /// The id and the reported `sources` are carried over untouched. A key the
    /// catalog does not know is a no-op: the window closed before this update
    /// reached us, and re-adding it would resurrect a retired id.
    ///
    /// `primary` is a statement about this window, not about the others: `true`
    /// moves the hint here, `false` leaves the hint alone. A caller that is not
    /// reporting focus passes `false` and does not disturb someone else's hint.
    pub fn changed(
        &mut self,
        key: WindowKey,
        meta: WindowMeta,
        primary: bool,
    ) -> Vec<CatalogChange> {
        let Some(&id) = self.by_key.get(&key) else {
            return Vec::new();
        };
        let Some(current) = self.entries.get(&id) else {
            return Vec::new();
        };

        let next = WindowInfo {
            id,
            title: meta.title,
            app_id: meta.app_id,
            role: meta.role,
            width: meta.width,
            height: meta.height,
            focused: meta.focused,
            fullscreen: meta.fullscreen,
            primary: current.primary || primary,
            sources: current.sources,
            has_overlays: meta.has_overlays,
        };

        let differs = next != *current;
        // The hint move is computed against the catalog, not against this
        // window's old flag, so a `Changed` can never leave two entries
        // claiming to be primary.
        let hint_moves = primary && self.primary != Some(id);

        let mut changes = Vec::with_capacity(2);
        if differs {
            changes.push(CatalogChange::Changed(next.clone()));
        }
        self.entries.insert(id, next);
        if hint_moves {
            self.move_primary(Some(id));
            changes.push(CatalogChange::PrimaryChanged(Some(id)));
        }
        changes
    }

    /// Remove a window, emitting `Closed`, and clear the hint if it pointed
    /// here. Its id is retired for the rest of the session.
    pub fn closed(&mut self, key: WindowKey) -> Vec<CatalogChange> {
        let Some(id) = self.by_key.remove(&key) else {
            return Vec::new();
        };
        self.entries.remove(&id);

        let mut changes = Vec::with_capacity(2);
        changes.push(CatalogChange::Closed(id));
        if self.primary == Some(id) {
            self.primary = None;
            changes.push(CatalogChange::PrimaryChanged(None));
        }
        changes
    }

    /// Point the primary hint at a window, or clear it with `None`.
    ///
    /// Emits `PrimaryChanged` only when the id actually moves. A key that is
    /// not in the catalog is a no-op rather than a clear: the caller's intent
    /// was "make that window primary", and a window that has gone cannot be it.
    pub fn set_primary(&mut self, key: Option<WindowKey>) -> Vec<CatalogChange> {
        let next = match key {
            None => None,
            Some(key) => match self.by_key.get(&key) {
                Some(&id) => Some(id),
                None => return Vec::new(),
            },
        };

        if next == self.primary {
            return Vec::new();
        }
        self.move_primary(next);
        vec![CatalogChange::PrimaryChanged(next)]
    }

    /// Report which capture sources a window offers.
    ///
    /// Sources are metadata, like the title: changing them emits `Changed` and
    /// moves no picture. An id the catalog does not know is a no-op — a close
    /// can win the race against a buffer report.
    pub fn set_sources(&mut self, window: WindowId, sources: CaptureSources) -> Vec<CatalogChange> {
        let Some(entry) = self.entries.get_mut(&window) else {
            return Vec::new();
        };
        if entry.sources == sources {
            return Vec::new();
        }
        entry.sources = sources;
        vec![CatalogChange::Changed(entry.clone())]
    }

    /// The id a caller's key was given, if the window is still catalogued.
    pub fn window(&self, key: WindowKey) -> Option<WindowId> {
        self.by_key.get(&key).copied()
    }

    /// The current primary hint.
    pub fn primary(&self) -> Option<WindowId> {
        self.primary
    }

    /// Every entry, in id order.
    pub fn entries(&self) -> impl Iterator<Item = &WindowInfo> {
        self.entries.values()
    }

    /// Move the hint and keep the `primary` flag on every entry consistent with
    /// it, so `entries()` and `PrimaryChanged` never disagree.
    ///
    /// No `Changed` is emitted for the losing entry: `PrimaryChanged` is the
    /// event that says the hint moved, and a client that receives it does not
    /// need the old record re-sent.
    fn move_primary(&mut self, next: Option<WindowId>) {
        if let Some(previous) = self.primary
            && let Some(entry) = self.entries.get_mut(&previous)
        {
            entry.primary = false;
        }
        if let Some(next) = next
            && let Some(entry) = self.entries.get_mut(&next)
        {
            entry.primary = true;
        }
        self.primary = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nesprotocol::v4::control::WindowRole;

    /// A record with only the fields a test cares about set.
    fn meta(title: &str, width: u32, height: u32) -> WindowMeta {
        WindowMeta {
            title: title.to_owned(),
            width,
            height,
            ..WindowMeta::default()
        }
    }

    /// The window id of the single `Opened` change in `changes`.
    ///
    /// A primary window opening is `[Opened, PrimaryChanged]`, so the helper
    /// looks for the one `Opened` rather than requiring it to be the only
    /// change; anything else still fails the test.
    fn opened_id(changes: &[CatalogChange]) -> WindowId {
        let mut opened = changes.iter().filter_map(|change| match change {
            CatalogChange::Opened(info) => Some(info.id),
            _ => None,
        });
        let id = opened.next().expect("changes include an Opened");
        assert!(
            opened.next().is_none(),
            "expected exactly one Opened, got {changes:?}"
        );
        id
    }

    /// The ids carried by every `PrimaryChanged` in `changes`, in order.
    fn primary_events(changes: &[CatalogChange]) -> Vec<Option<WindowId>> {
        changes
            .iter()
            .filter_map(|change| match change {
                CatalogChange::PrimaryChanged(id) => Some(*id),
                _ => None,
            })
            .collect()
    }

    /// The catalog entry for `id`.
    fn entry(catalog: &WindowCatalogState, id: WindowId) -> WindowInfo {
        catalog
            .entries()
            .find(|info| info.id == id)
            .cloned()
            .expect("catalog entry exists")
    }

    #[test]
    fn a_key_keeps_its_id_across_metadata_changes() {
        let mut catalog = WindowCatalogState::new();
        let opened = catalog.opened(7, meta("Game", 1280, 720), false);
        let id = opened_id(&opened);
        assert_eq!(catalog.window(7), Some(id));

        let changed = catalog.changed(7, meta("Game — Level 2", 1920, 1080), false);
        match changed.as_slice() {
            [CatalogChange::Changed(info)] => {
                assert_eq!(info.id, id, "a metadata change must not mint a new id");
                assert_eq!(info.title, "Game — Level 2");
                assert_eq!((info.width, info.height), (1920, 1080));
            }
            other => panic!("expected exactly one Changed, got {other:?}"),
        }

        assert_eq!(catalog.window(7), Some(id));
        assert_eq!(catalog.entries().count(), 1);
        assert_eq!(entry(&catalog, id).title, "Game — Level 2");
    }

    #[test]
    fn ids_start_at_one_and_are_never_reused() {
        let mut catalog = WindowCatalogState::new();
        let first = opened_id(&catalog.opened(1, meta("A", 10, 10), false));
        let second = opened_id(&catalog.opened(2, meta("B", 10, 10), false));
        assert_eq!((first, second), (1, 2));

        // Opening a key that is already catalogued is a caller mistake; it must
        // not mint a second identity for the same window.
        assert!(catalog.opened(1, meta("A", 10, 10), false).is_empty());
        assert_eq!(catalog.window(1), Some(first));

        assert_eq!(catalog.closed(1), vec![CatalogChange::Closed(first)]);
        let third = opened_id(&catalog.opened(3, meta("C", 10, 10), false));
        assert_eq!(third, 3, "a closed window's id must not be reused");
        assert_eq!(catalog.window(1), None);
    }

    #[test]
    fn a_changed_window_emits_changed_only_when_a_field_changed() {
        let mut catalog = WindowCatalogState::new();
        let id = opened_id(&catalog.opened(4, meta("Editor", 800, 600), false));

        assert!(
            catalog
                .changed(4, meta("Editor", 800, 600), false)
                .is_empty(),
            "an identical record must not emit Changed"
        );

        let updates = [
            WindowMeta {
                app_id: Some("org.example.Editor".to_owned()),
                ..meta("Editor", 800, 600)
            },
            WindowMeta {
                role: WindowRole::Dialog,
                ..meta("Editor", 800, 600)
            },
            WindowMeta {
                focused: true,
                ..meta("Editor", 800, 600)
            },
            WindowMeta {
                fullscreen: true,
                ..meta("Editor", 800, 600)
            },
            WindowMeta {
                has_overlays: true,
                ..meta("Editor", 800, 600)
            },
            meta("Editor — saved", 800, 600),
        ];

        // Every field of the record is part of the comparison, not just the
        // title: a focus or overlay change has to reach the client too.
        for update in updates {
            let changes = catalog.changed(4, update.clone(), false);
            match changes.as_slice() {
                [CatalogChange::Changed(info)] => {
                    assert_eq!(info.id, id);
                    assert_eq!(info.title, update.title);
                    assert_eq!(info.app_id, update.app_id);
                    assert_eq!(info.role, update.role);
                    assert_eq!(
                        (info.focused, info.fullscreen),
                        (update.focused, update.fullscreen)
                    );
                    assert_eq!(info.has_overlays, update.has_overlays);
                }
                other => panic!("expected exactly one Changed for {update:?}, got {other:?}"),
            }
            assert!(
                catalog.changed(4, update.clone(), false).is_empty(),
                "repeating the same record must not emit Changed"
            );
        }
    }

    #[test]
    fn closing_a_window_removes_it_and_emits_closed() {
        let mut catalog = WindowCatalogState::new();
        let id = opened_id(&catalog.opened(9, meta("Doomed", 640, 480), false));
        assert_eq!(catalog.entries().count(), 1);

        assert_eq!(catalog.closed(9), vec![CatalogChange::Closed(id)]);
        assert_eq!(catalog.window(9), None);
        assert_eq!(catalog.entries().count(), 0);
        assert!(
            catalog.closed(9).is_empty(),
            "closing a window that is already gone is a no-op"
        );

        // The catalog is still usable, and the surviving window keeps its id.
        let other = opened_id(&catalog.opened(10, meta("Keeper", 640, 480), false));
        assert_ne!(other, id);
        assert_eq!(catalog.entries().count(), 1);
    }

    #[test]
    fn primary_changes_only_when_the_primary_window_changes() {
        let mut catalog = WindowCatalogState::new();
        let a_changes = catalog.opened(20, meta("A", 100, 100), true);
        let a = opened_id(&a_changes);
        assert_eq!(
            primary_events(&a_changes),
            vec![Some(a)],
            "an opening primary window sets the hint"
        );
        assert!(entry(&catalog, a).primary);
        assert_eq!(catalog.primary(), Some(a));

        let b_changes = catalog.opened(21, meta("B", 100, 100), false);
        let b = opened_id(&b_changes);
        assert!(
            primary_events(&b_changes).is_empty(),
            "a non-primary window opening must not disturb the hint"
        );
        assert!(!entry(&catalog, b).primary);

        // Asking for the window that is already primary is not a change.
        assert!(catalog.set_primary(Some(20)).is_empty());
        assert_eq!(catalog.primary(), Some(a));

        assert_eq!(
            catalog.set_primary(Some(21)),
            vec![CatalogChange::PrimaryChanged(Some(b))]
        );
        assert_eq!(catalog.primary(), Some(b));
        assert!(
            !entry(&catalog, a).primary,
            "the old primary flag is cleared"
        );
        assert!(entry(&catalog, b).primary);

        // A metadata update that says "this is primary" folds the hint move in
        // rather than needing a second caller.
        let folded = catalog.changed(20, meta("A", 100, 100), true);
        assert_eq!(
            folded,
            vec![
                CatalogChange::Changed(entry(&catalog, a).clone()),
                CatalogChange::PrimaryChanged(Some(a)),
            ]
        );
        assert_eq!(catalog.primary(), Some(a));
        assert!(!entry(&catalog, b).primary);
        assert!(catalog.set_primary(Some(20)).is_empty());

        // Clearing, and clearing again.
        assert_eq!(
            catalog.set_primary(None),
            vec![CatalogChange::PrimaryChanged(None)]
        );
        assert_eq!(catalog.primary(), None);
        assert!(catalog.set_primary(None).is_empty());

        // A key the catalog does not know cannot become primary, and must not
        // clear a hint someone else set.
        assert_eq!(
            catalog.set_primary(Some(20)),
            vec![CatalogChange::PrimaryChanged(Some(a))]
        );
        assert!(catalog.set_primary(Some(404)).is_empty());
        assert_eq!(catalog.primary(), Some(a));

        // Closing the primary window clears the hint.
        assert_eq!(
            catalog.closed(20),
            vec![
                CatalogChange::Closed(a),
                CatalogChange::PrimaryChanged(None)
            ]
        );
        assert_eq!(catalog.primary(), None);
    }

    #[test]
    fn sources_are_metadata_and_default_to_none() {
        let mut catalog = WindowCatalogState::new();
        let id = opened_id(&catalog.opened(30, meta("Vulkan game", 1920, 1080), false));
        assert_eq!(
            entry(&catalog, id).sources,
            CaptureSources::NONE,
            "a catalogued window starts with no usable source"
        );

        let promoted = catalog.set_sources(id, CaptureSources::COMPOSITOR);
        match promoted.as_slice() {
            [CatalogChange::Changed(info)] => {
                assert_eq!(info.id, id);
                assert_eq!(info.sources, CaptureSources::COMPOSITOR);
                assert_eq!(
                    info.title, "Vulkan game",
                    "sources are metadata; the rest of the record is unchanged"
                );
            }
            other => panic!("expected exactly one Changed, got {other:?}"),
        }
        assert!(
            catalog
                .set_sources(id, CaptureSources::COMPOSITOR)
                .is_empty(),
            "reporting the same sources again is not a change"
        );

        // A metadata update must not wipe the source the capture side reported.
        assert!(
            catalog
                .changed(30, meta("Vulkan game", 1920, 1080), false)
                .is_empty()
        );
        assert_eq!(entry(&catalog, id).sources, CaptureSources::COMPOSITOR);

        assert!(
            catalog.set_sources(999, CaptureSources::LAYER).is_empty(),
            "an unknown id is a no-op"
        );

        let withdrawn = catalog.set_sources(id, CaptureSources::NONE);
        match withdrawn.as_slice() {
            [CatalogChange::Changed(info)] => {
                assert_eq!(info.id, id);
                assert!(info.sources.is_empty());
            }
            other => panic!("expected exactly one Changed, got {other:?}"),
        }
    }
}
