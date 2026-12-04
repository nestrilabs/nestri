//! Where each presenter's window goes, and which presenter has focus.
//!
//! Placement is a pure function of three things: the presenter's index in the
//! plan, the picture size the presenter will show, and the monitor's physical
//! rectangle. Nothing here touches a window, a device or a session, so the
//! cascade and the clamp can be tested without a display.
//!
//! Two small registries sit beside it. [`PlacementMemory`] remembers where a
//! remote window was last put, keyed by the remote id rather than by the
//! native window: a native window is destroyed on close, but the remote window
//! can be presented again in the same process and should come back where it
//! was. [`FocusOwner`] records which presenter last reported
//! [`winit::event::WindowEvent::Focused`]. It is a marker only -- focusing one
//! presenter never stops, re-profiles or retires another.

use std::collections::HashMap;

use nesprotocol::v4::ids::WindowId as RemoteWindowId;
use winit::window::WindowId;

/// A monitor's physical rectangle: left, top, width, height.
///
/// winit reports monitors in physical pixels; a window placed with
/// [`winit::dpi::PhysicalPosition`] and sized with
/// [`winit::dpi::PhysicalSize`] uses the same units, so no scale factor is
/// applied twice.
pub type MonitorRect = (i32, i32, u32, u32);

/// How far each successive window steps down and to the right, in physical
/// pixels.
pub const CASCADE_STEP: i32 = 24;

/// Where the `index`-th presenter goes on `monitor`.
///
/// The cascade starts at the monitor's top-left corner and steps by
/// [`CASCADE_STEP`] per index, then the whole window is clamped inside the
/// monitor: a window never hangs off the right or bottom edge, and one larger
/// than its monitor keeps its top-left corner on screen instead of going
/// negative. Pure: the monitor rectangle is a parameter, never a display
/// query, so this can be checked without a compositor.
pub fn cascade_position(index: usize, size: (u32, u32), monitor: MonitorRect) -> (i32, i32) {
    let (left, top, _width, _height) = monitor;
    let step = i32::try_from(index)
        .unwrap_or(i32::MAX)
        .saturating_mul(CASCADE_STEP);
    clamp_inside(
        (left.saturating_add(step), top.saturating_add(step)),
        size,
        monitor,
    )
}

/// Move `position` so the whole window is inside `monitor`.
///
/// The lower bound is the monitor's origin, which is also what a window wider
/// or taller than its monitor gets: there is no position that fits it, and the
/// top-left corner is the only visible, predictable answer.
pub fn clamp_inside(position: (i32, i32), size: (u32, u32), monitor: MonitorRect) -> (i32, i32) {
    let (left, top, width, height) = monitor;
    (
        position.0.clamp(left, max_origin(left, width, size.0)),
        position.1.clamp(top, max_origin(top, height, size.1)),
    )
}

/// The largest origin at which a window of `span` still ends inside a monitor
/// of `monitor_span`, along one axis.
fn max_origin(monitor_start: i32, monitor_span: u32, span: u32) -> i32 {
    let room = monitor_span.saturating_sub(span);
    monitor_start.saturating_add(i32::try_from(room).unwrap_or(i32::MAX))
}

/// Where each remote window was last placed, for as long as this memory lives
/// (one `MultiWindowApp`, one process's presentation run).
///
/// Keyed by the remote id, not the native window: the native window is
/// destroyed when its presenter closes, but the same remote window can be
/// presented again and belongs where it was. Positions are remembered exactly
/// as placed (clamped when assigned), and a remembered position is clamped
/// again against the monitor it is now being placed on, so a monitor that
/// disappeared does not leave a window off screen.
#[derive(Debug, Default, Clone)]
pub struct PlacementMemory {
    last: HashMap<RemoteWindowId, (i32, i32)>,
}

impl PlacementMemory {
    pub fn new() -> Self {
        Self::default()
    }

    /// The position this remote window was last placed at, if it has been.
    pub fn last_position(&self, window: RemoteWindowId) -> Option<(i32, i32)> {
        self.last.get(&window).copied()
    }

    /// Record where a window ended up.
    ///
    /// Used both for the position the shell assigns and for
    /// [`winit::event::WindowEvent::Moved`], where the platform reports a user
    /// drag. Wayland never reports a move, so there the memory is the shell's
    /// own decisions only.
    pub fn remember(&mut self, window: RemoteWindowId, position: (i32, i32)) {
        self.last.insert(window, position);
    }

    /// Place one presenter: its remembered position if it has one, otherwise
    /// the cascade for `index`. Either way the result is clamped inside
    /// `monitor` and then remembered.
    pub fn place(
        &mut self,
        window: RemoteWindowId,
        index: usize,
        size: (u32, u32),
        monitor: MonitorRect,
    ) -> (i32, i32) {
        let position = self
            .last_position(window)
            .unwrap_or_else(|| cascade_position(index, size, monitor));
        let position = clamp_inside(position, size, monitor);
        self.remember(window, position);
        position
    }
}

/// Which presenter owns focus.
///
/// A marker, not a lifecycle: moving focus changes this and nothing else. The
/// presenter that loses focus keeps its session, its profile and its window;
/// closing the owner leaves no owner rather than promoting a sibling.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FocusOwner {
    owner: Option<WindowId>,
}

impl FocusOwner {
    pub fn owner(&self) -> Option<WindowId> {
        self.owner
    }

    pub fn is_owner(&self, window: WindowId) -> bool {
        self.owner == Some(window)
    }

    /// Make `window` the focus owner, returning the window it replaced.
    pub fn focus(&mut self, window: WindowId) -> Option<WindowId> {
        self.owner.replace(window)
    }

    /// Forget `window` if it is the owner. Returns whether it was.
    ///
    /// A closed window cannot own focus; no other window takes its place.
    pub fn release(&mut self, window: WindowId) -> bool {
        if self.owner == Some(window) {
            self.owner = None;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONITOR: MonitorRect = (0, 0, 1920, 1080);

    fn winit_id(raw: u64) -> WindowId {
        WindowId::from(raw)
    }

    /// Each presenter starts one step further down and right than the one
    /// before it, measured from the monitor's own origin so a display that is
    /// not at (0, 0) still cascades onto itself.
    #[test]
    fn a_cascade_steps_down_and_right() {
        let size = (800, 600);

        assert_eq!(cascade_position(0, size, MONITOR), (0, 0));
        assert_eq!(cascade_position(1, size, MONITOR), (24, 24));
        assert_eq!(cascade_position(3, size, MONITOR), (72, 72));

        assert_eq!(
            cascade_position(1, size, (-1920, 0, 1920, 1080)),
            (-1896, 24),
            "a monitor left of the primary cascades from its own origin"
        );
        assert_eq!(
            cascade_position(2, size, (0, 1080, 1920, 1080)),
            (48, 1128),
            "a monitor below the primary cascades from its own origin"
        );
    }

    /// The cascade stops at the monitor's right and bottom edges: the whole
    /// window stays visible, and a window larger than the monitor keeps its
    /// top-left corner on screen rather than going negative.
    #[test]
    fn a_window_is_clamped_inside_the_monitor() {
        assert_eq!(
            cascade_position(100, (800, 600), MONITOR),
            (1120, 480),
            "the last step that still fits the whole window"
        );
        assert_eq!(
            cascade_position(100, (800, 600), (100, 50, 1920, 1080)),
            (1220, 530),
            "the clamp is relative to the monitor, not to the screen origin"
        );
        assert_eq!(
            cascade_position(100, (2000, 1200), MONITOR),
            (0, 0),
            "a window larger than its monitor still starts on screen"
        );
        assert_eq!(
            cascade_position(100, (800, 600), (-1920, 0, 1920, 1080)),
            (-800, 480),
            "a negative-origin monitor clamps at its own right edge"
        );
    }

    /// A remote id that was already placed comes back to that position, even
    /// at a later plan index, for as long as the memory lives. An unplaced id
    /// cascades, and a remembered position from a monitor that is gone is
    /// clamped back onto the current one instead of being used off screen.
    #[test]
    fn a_remembered_position_is_reused_for_the_same_remote_window() {
        let mut memory = PlacementMemory::new();
        let size = (800, 600);

        assert_eq!(memory.place(7, 0, size, MONITOR), (0, 0));
        assert_eq!(
            memory.place(7, 2, size, MONITOR),
            (0, 0),
            "a known remote window keeps its position, not its new index"
        );
        assert_eq!(
            memory.place(8, 1, size, MONITOR),
            (24, 24),
            "an unknown remote window cascades at its index"
        );
        assert_eq!(memory.last_position(7), Some((0, 0)));

        memory.remember(7, (5000, 5000));
        assert_eq!(
            memory.place(7, 0, size, MONITOR),
            (1120, 480),
            "a remembered position off the current monitor is clamped, not trusted"
        );
    }

    /// Exactly one presenter owns focus. Releasing a window that is not the
    /// owner is a no-op, and releasing the owner leaves no owner rather than
    /// handing focus to a sibling.
    #[test]
    fn focus_is_owned_by_one_window_at_a_time() {
        let mut focus = FocusOwner::default();
        assert_eq!(focus.owner(), None);

        assert_eq!(focus.focus(winit_id(100)), None);
        assert!(focus.is_owner(winit_id(100)));
        assert_eq!(
            focus.focus(winit_id(101)),
            Some(winit_id(100)),
            "the newer focus takes over and reports the window it replaced"
        );
        assert!(!focus.is_owner(winit_id(100)));

        assert!(
            !focus.release(winit_id(100)),
            "releasing a window that is not the owner changes nothing"
        );
        assert!(focus.is_owner(winit_id(101)));

        assert!(focus.release(winit_id(101)));
        assert_eq!(focus.owner(), None, "a closed owner hands focus to nobody");
    }
}
