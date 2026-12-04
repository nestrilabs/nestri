//! Remote pointer presence, and the small cursors it draws.
//!
//! Presence is not input. Every presenter sends its own pointer position for
//! the window it presents, even while it holds no lease, and the host relays
//! it to the window's other viewers (Plan 3B Task 8). This module is the
//! receiving side: a map keyed by `(connection, window)` that survives the
//! hide toggle, drops a connection's entries when the host says the cursor
//! left, and paints a semi-transparent marker over the picture.
//!
//! The map is deliberately independent of drawing. Hiding remote cursors is a
//! local view choice, not a protocol event: the entries keep arriving and the
//! toggle only decides whether [`RemoteCursors::draw`] emits anything.

use std::collections::BTreeMap;

use nespaint::{Bounds, Corners, Fill, Quad, Rgba, Scene, Text, TextStyle};
use nesprotocol::v4::input::{CursorPresence, POINTER_COORDINATE_MAX};

/// How large a remote cursor is drawn, in points.
const CURSOR_RADIUS: f32 = 5.0;
/// The darker disc inside the translucent ring, so a light picture still
/// shows an edge.
const CURSOR_CORE: f32 = 2.0;

/// The picture's rectangle inside a window that letterboxes it.
///
/// Aspect-fit, using the same arithmetic as the renderer's blit viewport: a
/// 1920x1080 picture in a 1920x1440 window is `(0, 180, 1920, 1080)`, with a
/// 180-pixel bar above and below. Coordinates on the wire are relative to this
/// rectangle, never to the window, or a cursor would drift into the bars and
/// land at the wrong place in the picture.
///
/// Returns `(x, y, width, height)` in the window's units (pixels when the
/// inputs are physical, points when they are logical). A zero picture or
/// window has no rectangle; the window's full extent is returned so a
/// degenerate size does not divide by zero.
pub fn picture_rect(picture_size: (u32, u32), window_size: (u32, u32)) -> (f64, f64, f64, f64) {
    let (pw, ph) = (f64::from(picture_size.0), f64::from(picture_size.1));
    let (ww, wh) = (f64::from(window_size.0), f64::from(window_size.1));
    if pw == 0.0 || ph == 0.0 || ww == 0.0 || wh == 0.0 {
        return (0.0, 0.0, ww, wh);
    }
    let picture_aspect = pw / ph;
    if picture_aspect > ww / wh {
        // Wider than the window: full width, bars above and below.
        let h = ww / picture_aspect;
        (0.0, (wh - h) * 0.5, ww, h)
    } else {
        // Taller than the window: full height, pillars left and right.
        let w = wh * picture_aspect;
        ((ww - w) * 0.5, 0.0, w, wh)
    }
}

/// Map a window position into the picture's normalized millionths.
///
/// The position is measured from the picture rect, not the window, so a point
/// in a letterbox bar clamps to the picture's edge instead of describing a
/// place outside it. This is the same mapping the host applies to presence, so
/// a local pointer and a remote cursor agree.
pub fn picture_coordinates(
    position: (f64, f64),
    picture_size: (u32, u32),
    window_size: (u32, u32),
) -> (u32, u32) {
    let (px, py, pw, ph) = picture_rect(picture_size, window_size);
    if pw <= 0.0 || ph <= 0.0 {
        return (0, 0);
    }
    let x = ((position.0 - px) / pw).clamp(0.0, 1.0);
    let y = ((position.1 - py) / ph).clamp(0.0, 1.0);
    (
        (x * f64::from(POINTER_COORDINATE_MAX)).round() as u32,
        (y * f64::from(POINTER_COORDINATE_MAX)).round() as u32,
    )
}

/// The remote cursors this client currently knows about.
///
/// Keyed by the host's connection id and the window, because one connection
/// may present several windows and each window has its own cursor. The sender
/// is excluded by the host, so no entry here is this client's own pointer.
#[derive(Debug, Default)]
pub struct RemoteCursors {
    entries: BTreeMap<(u64, u32), CursorPresence>,
}

impl RemoteCursors {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply one host presence message.
    ///
    /// A removal (`removed`) deletes the entry and returns `false`. A
    /// malformed entry — no connection, no window, or a coordinate outside
    /// the window — is ignored rather than drawn at a guessed place. Returns
    /// whether a cursor is now stored.
    pub fn update(&mut self, presence: CursorPresence) -> bool {
        if presence.removed {
            self.entries.remove(&(presence.connection, presence.window));
            return false;
        }
        if presence.connection == 0
            || presence.window == 0
            || presence.x > POINTER_COORDINATE_MAX
            || presence.y > POINTER_COORDINATE_MAX
        {
            return false;
        }
        self.entries
            .insert((presence.connection, presence.window), presence);
        true
    }

    /// Forget every cursor belonging to one connection.
    pub fn remove_connection(&mut self, connection: u64) {
        self.entries.retain(|(stored, _), _| *stored != connection);
    }

    /// Forget every cursor on one window.
    pub fn remove_window(&mut self, window: u32) {
        self.entries.retain(|(_, stored), _| *stored != window);
    }

    /// How many cursors are stored, across every window.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether any cursor is stored for `window`.
    pub fn has_window(&self, window: u32) -> bool {
        self.entries.keys().any(|(_, stored)| *stored == window)
    }

    /// One window's cursors, in connection order.
    pub fn for_window(&self, window: u32) -> impl Iterator<Item = &CursorPresence> {
        self.entries
            .values()
            .filter(move |presence| presence.window == window)
    }

    /// Draw every cursor on `window` into `scene`, or nothing when hidden.
    ///
    /// `area` is the picture's rectangle in points; coordinates are millionths
    /// of it, the same fixed point the wire carries. `hidden` is the local
    /// toggle and changes only what is emitted: the stored entries are
    /// untouched, so showing them again needs no new message from the host.
    ///
    /// Each marker is a translucent circle with a darker core and the
    /// connection number beside it, so two remote pointers are distinguishable.
    pub fn draw(
        &self,
        window: u32,
        area: Bounds,
        hidden: bool,
        text: &mut Text,
        scale: f32,
        scene: &mut Scene,
    ) {
        if hidden {
            return;
        }
        let style = TextStyle::new("Geist", 600, 11.0);
        for presence in self.for_window(window) {
            let x = area.origin[0] + area.size[0] * presence.x as f32 / 1_000_000.0;
            let y = area.origin[1] + area.size[1] * presence.y as f32 / 1_000_000.0;
            let ring = Bounds::new(
                x - CURSOR_RADIUS,
                y - CURSOR_RADIUS,
                CURSOR_RADIUS * 2.0,
                CURSOR_RADIUS * 2.0,
            );
            scene.quad(Quad::new(
                ring,
                Corners::circular(CURSOR_RADIUS),
                Fill::solid(Rgba([0.35, 0.62, 1.0, 0.55])),
            ));
            let core = Bounds::new(
                x - CURSOR_CORE,
                y - CURSOR_CORE,
                CURSOR_CORE * 2.0,
                CURSOR_CORE * 2.0,
            );
            scene.quad(Quad::new(
                core,
                Corners::circular(CURSOR_CORE),
                Fill::solid(Rgba([0.02, 0.03, 0.06, 0.75])),
            ));
            let label = format!("#{}", presence.connection);
            let layout = text.layout(&label, &style, None, scale);
            text.paint(
                scene,
                &layout,
                [x + CURSOR_RADIUS + 2.0, y + CURSOR_RADIUS + 1.0],
                Rgba([0.85, 0.9, 1.0, 0.75]),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn presence(connection: u64, window: u32, x: u32, y: u32) -> CursorPresence {
        CursorPresence {
            connection,
            window,
            x,
            y,
            buttons: 0,
            removed: false,
        }
    }

    fn area() -> Bounds {
        Bounds::new(0.0, 0.0, 800.0, 600.0)
    }

    fn draw(cursors: &RemoteCursors, window: u32, hidden: bool) -> Scene {
        let mut text = Text::geist();
        let mut scene = Scene::new();
        cursors.draw(window, area(), hidden, &mut text, 1.0, &mut scene);
        scene
    }

    #[test]
    fn a_picture_rect_is_aspect_fit_inside_the_window() {
        // 1920x1080 in 1920x1440: full width, 180-pixel bars above and below.
        assert_eq!(
            picture_rect((1920, 1080), (1920, 1440)),
            (0.0, 180.0, 1920.0, 1080.0)
        );
        // 1080x1920 in 1920x1080: full height, pillars left and right.
        let (x, y, w, h) = picture_rect((1080, 1920), (1920, 1080));
        assert_eq!((y, h), (0.0, 1080.0));
        assert_eq!(w, 607.5);
        assert_eq!(x, (1920.0 - 607.5) * 0.5);
        // A malformed size has no rectangle to divide by.
        assert_eq!(
            picture_rect((0, 1080), (1920, 1440)),
            (0.0, 0.0, 1920.0, 1440.0)
        );
        assert_eq!(picture_rect((1920, 1080), (0, 0)), (0.0, 0.0, 0.0, 0.0));
    }

    #[test]
    fn a_letterboxed_window_maps_presence_to_the_picture() {
        let picture = (1920, 1080);
        let window = (1920, 1440);
        // The picture's centre, not the window's: the window's centre is 720,
        // which is the picture's bottom edge in this letterbox.
        assert_eq!(
            picture_coordinates((960.0, 720.0), picture, window),
            (500_000, 500_000)
        );
        assert_eq!(
            picture_coordinates((960.0, 180.0), picture, window),
            (500_000, 0)
        );
        assert_eq!(
            picture_coordinates((960.0, 1260.0), picture, window),
            (500_000, 1_000_000)
        );
        // A point in a bar clamps to the picture's edge.
        assert_eq!(
            picture_coordinates((960.0, 90.0), picture, window),
            (500_000, 0)
        );
        assert_eq!(
            picture_coordinates((960.0, 1350.0), picture, window),
            (500_000, 1_000_000)
        );
        assert_eq!(
            picture_coordinates((-40.0, 720.0), picture, window),
            (0, 500_000)
        );
    }

    #[test]
    fn drawing_uses_the_picture_rect_not_the_window() {
        let mut cursors = RemoteCursors::new();
        assert!(cursors.update(presence(7, 7, 500_000, 500_000)));
        let mut text = Text::geist();
        let mut scene = Scene::new();
        let (x, y, w, h) = picture_rect((1920, 1080), (1920, 1440));
        cursors.draw(
            7,
            Bounds::new(x as f32, y as f32, w as f32, h as f32),
            false,
            &mut text,
            1.0,
            &mut scene,
        );
        let centre = match &scene.primitives[0] {
            nespaint::Primitive::Quad(quad) => quad.bounds,
            other => panic!("expected the cursor ring, got {other:?}"),
        };
        assert_eq!(
            centre.origin,
            [960.0 - CURSOR_RADIUS, 720.0 - CURSOR_RADIUS],
            "the cursor is centred on the picture, not on the window"
        );
    }

    #[test]
    fn remote_cursors_are_not_drawn_for_a_different_window() {
        let mut cursors = RemoteCursors::new();
        assert!(cursors.update(presence(7, 7, 100_000, 200_000)));

        assert!(
            draw(&cursors, 8, false).primitives.is_empty(),
            "a cursor on window 7 must not appear over window 8"
        );
        assert!(
            !draw(&cursors, 7, false).primitives.is_empty(),
            "the window the cursor names draws it"
        );
    }

    #[test]
    fn hiding_remote_cursors_keeps_their_state() {
        let mut cursors = RemoteCursors::new();
        assert!(cursors.update(presence(7, 7, 500_000, 500_000)));

        assert!(
            draw(&cursors, 7, true).primitives.is_empty(),
            "hidden means nothing is emitted"
        );
        assert_eq!(cursors.len(), 1, "the toggle is drawing, not state");
        assert!(cursors.has_window(7));
        assert!(
            !draw(&cursors, 7, false).primitives.is_empty(),
            "showing again needs no new presence message"
        );
    }

    #[test]
    fn a_removal_forgets_only_that_connections_cursor() {
        let mut cursors = RemoteCursors::new();
        assert!(cursors.update(presence(1, 7, 10, 10)));
        assert!(cursors.update(presence(2, 7, 20, 20)));

        assert!(!cursors.update(CursorPresence {
            removed: true,
            ..presence(1, 7, 10, 10)
        }));

        assert_eq!(cursors.len(), 1);
        let remaining: Vec<u64> = cursors.for_window(7).map(|p| p.connection).collect();
        assert_eq!(remaining, vec![2]);
    }

    #[test]
    fn removing_a_connection_or_window_drops_its_entries() {
        let mut cursors = RemoteCursors::new();
        assert!(cursors.update(presence(1, 7, 10, 10)));
        assert!(cursors.update(presence(1, 8, 20, 20)));
        assert!(cursors.update(presence(2, 8, 30, 30)));

        cursors.remove_connection(1);
        assert_eq!(cursors.len(), 1);
        assert!(cursors.for_window(7).next().is_none());
        assert_eq!(
            cursors
                .for_window(8)
                .map(|p| p.connection)
                .collect::<Vec<_>>(),
            vec![2]
        );

        cursors.remove_window(8);
        assert!(cursors.is_empty());
    }

    #[test]
    fn a_malformed_presence_is_not_stored() {
        let mut cursors = RemoteCursors::new();
        assert!(
            !cursors.update(presence(0, 7, 0, 0)),
            "connection 0 is not a host id"
        );
        assert!(
            !cursors.update(presence(1, 0, 0, 0)),
            "window 0 names nothing"
        );
        assert!(
            !cursors.update(presence(1, 7, POINTER_COORDINATE_MAX + 1, 0)),
            "a coordinate outside the window is refused, not clamped"
        );
        assert!(cursors.is_empty());
    }
}
