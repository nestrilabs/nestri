//! The client's view of the host's window catalog.
//!
//! The host publishes windows on the reliable control channel as [`WindowInfo`]
//! records. This module is
//! only that view: it remembers which windows are open, what the host said
//! about them, and which one the host currently calls primary. It does not
//! subscribe, route media, or keep pixels — a catalog entry is a hint for
//! selection and a source of titles.
//!
//! # Why a separate type
//!
//! The session needs a catalog that can answer "is this window open?" and "what
//! did the host say about it?" without also owning subscriptions. Keeping the
//! map behind one type means the session cannot accidentally drop a window's
//! metadata while closing one window's subscription, and the primary hint has
//! exactly one home.

use std::collections::HashMap;

use nesprotocol::v4::control::WindowInfo;
use nesprotocol::v4::ids::WindowId;

/// The open windows, as the host last described them.
///
/// Window ids are stable for the session and are never minted as zero. The
/// catalog preserves every field of the record the host sent; it interprets
/// none of them beyond the primary hint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowCatalog {
    windows: HashMap<WindowId, WindowInfo>,
    primary: Option<WindowId>,
}

impl WindowCatalog {
    /// An empty catalog.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a window opening. Returns whether it was not already open.
    ///
    /// A duplicate open of the same id replaces the record and is not an
    /// opening: subscriptions are driven by the state change, not by the
    /// message count, so a host retry does not subscribe twice.
    pub fn open(&mut self, info: WindowInfo) -> bool {
        if info.primary {
            self.set_primary(Some(info.id));
        } else if self.primary == Some(info.id) {
            // The record says this window is no longer primary. Keeping the
            // hint would leave the catalog claiming a window the host just
            // denied.
            self.set_primary(None);
        }
        self.windows.insert(info.id, info).is_none()
    }

    /// Replace a catalogued window's record. Returns whether it was open.
    ///
    /// A change for a window that is not open is ignored: a change is not an
    /// opening, and inventing an entry from it would subscribe to a window the
    /// client never saw open.
    pub fn changed(&mut self, info: WindowInfo) -> bool {
        if !self.windows.contains_key(&info.id) {
            return false;
        }
        if info.primary {
            self.set_primary(Some(info.id));
        } else if self.primary == Some(info.id) {
            self.set_primary(None);
        }
        self.windows.insert(info.id, info).is_some()
    }

    /// Remove a window. Returns the record it had, if any.
    pub fn close(&mut self, window: WindowId) -> Option<WindowInfo> {
        if self.primary == Some(window) {
            self.primary = None;
        }
        self.windows.remove(&window)
    }

    /// Set the host's primary hint, or clear it.
    ///
    /// The hint and the records' `primary` flags are kept in agreement, so a
    /// caller reading either sees the same window. A hint naming a window that
    /// is not open is remembered anyway: the window may open next, and the hint
    /// is the host's statement, not this catalog's inference.
    pub fn set_primary(&mut self, window: Option<WindowId>) {
        self.primary = window;
        for (id, info) in self.windows.iter_mut() {
            info.primary = Some(*id) == window;
        }
    }

    /// The host's current primary hint.
    pub fn primary(&self) -> Option<WindowId> {
        self.primary
    }

    /// Whether the window is currently open.
    pub fn contains(&self, window: WindowId) -> bool {
        self.windows.contains_key(&window)
    }

    /// The record for an open window.
    pub fn get(&self, window: WindowId) -> Option<&WindowInfo> {
        self.windows.get(&window)
    }

    /// How many windows are open.
    pub fn len(&self) -> usize {
        self.windows.len()
    }

    /// Whether no windows are open.
    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    /// Every open window, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = &WindowInfo> {
        self.windows.values()
    }
}
