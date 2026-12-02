//! The host's cursor, as the transport receives it and the renderer draws it.

use std::sync::Arc;

#[derive(Debug, Clone, Default)]
pub struct CursorState {
    pub x: f32,
    pub y: f32,
    pub visible: bool,
    pub image: Option<CursorImage>,
}

#[derive(Debug, Clone)]
pub struct CursorImage {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    /// Shared rather than owned, so the render loop's per-frame snapshot of
    /// the cursor state is a reference count and not a copy, and so the
    /// renderer can tell an image it already uploaded from a new one.
    pub rgba: Arc<[u8]>,
}
