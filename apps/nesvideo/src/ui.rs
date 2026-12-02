//! The debug overlay's widgets, drawn with `nespaint`.
//!
//! An immediate-mode kit, shaped like the part of egui the overlay used —
//! `label`, `separator`, `horizontal`, `checkbox`, `button`, `slider`,
//! `combo`, `selectable_value` — so `debug_overlay.rs` reads as it did. It is
//! nothing more: windows stack in call order, there is no keyboard focus, and
//! a widget the overlay does not call does not exist here.
//!
//! Units are logical points; the painter scales by the window's scale factor.
//! Input arrives through [`Input::on_window_event`] under the same gate egui's
//! did (Alt held, or the full overlay up), and never decides what reaches the
//! game.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::RangeInclusive;

use nespaint::{Bounds, Corners, Fill, Quad, Rgba, Scene, Text, TextLayout, TextStyle};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};

// --- style -----------------------------------------------------------------

const FONT: &str = "Geist";
const TEXT_SIZE: f32 = 12.0;
const LINE: f32 = 15.0;
const SPACING: f32 = 3.0;
const PAD: f32 = 8.0;
const TITLE_H: f32 = 22.0;
const WIDGET_H: f32 = 18.0;
const SLIDER_W: f32 = 120.0;
const TOOLTIP_W: f32 = 280.0;
const STRIP_PAD: [f32; 2] = [8.0, 3.0];

const TEXT: Rgba = Rgba::grey8(222);
const WEAK: Rgba = Rgba::grey8(140);
const DISABLED: Rgba = Rgba::grey8(96);
const WINDOW_FILL: Rgba = Rgba([0.0, 0.0, 0.0, 200.0 / 255.0]);
const WINDOW_EDGE: Rgba = Rgba::grey8(60);
const TITLE_FILL: Rgba = Rgba([1.0, 1.0, 1.0, 0.06]);
const STRIP_FILL: Rgba = Rgba([0.0, 0.0, 0.0, 170.0 / 255.0]);
const TOOLTIP_FILL: Rgba = Rgba::grey8(22);
const CONTROL: Rgba = Rgba::grey8(60);
const CONTROL_HOVER: Rgba = Rgba::grey8(78);
const CONTROL_ACTIVE: Rgba = Rgba::grey8(96);
const ACCENT: Rgba = Rgba::rgb8(90, 140, 220);

// --- input -----------------------------------------------------------------

/// Pointer state for one frame, in logical points.
#[derive(Default)]
pub struct Input {
    pub pointer: Option<[f32; 2]>,
    pub down: bool,
    pub pressed: bool,
    pub released: bool,
    /// Points, positive when scrolling content up (wheel toward the user).
    pub scroll: f32,
}

impl Input {
    pub fn on_window_event(&mut self, event: &WindowEvent, scale_factor: f64) {
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                let p = position.to_logical::<f32>(scale_factor);
                self.pointer = Some([p.x, p.y]);
            }
            WindowEvent::CursorLeft { .. } => self.pointer = None,
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => match state {
                ElementState::Pressed => {
                    self.down = true;
                    self.pressed = true;
                }
                ElementState::Released => {
                    self.down = false;
                    self.released = true;
                }
            },
            WindowEvent::MouseWheel { delta, .. } => {
                self.scroll += match delta {
                    MouseScrollDelta::LineDelta(_, y) => y * LINE * 3.0,
                    MouseScrollDelta::PixelDelta(p) => p.to_logical::<f32>(scale_factor).y,
                };
            }
            _ => {}
        }
    }

    /// Forget this frame's edges; call after the frame's UI has run.
    pub fn end_frame(&mut self) {
        self.pressed = false;
        self.released = false;
        self.scroll = 0.0;
    }
}

// --- memory ----------------------------------------------------------------

#[derive(Clone, Copy)]
struct WindowState {
    pos: [f32; 2],
    /// Content size measured last frame, which the frame and the right-aligned
    /// rows lay out against.
    content: [f32; 2],
    /// `Some` once a resizable window has been sized by hand.
    size: Option<[f32; 2]>,
    collapsed: bool,
    /// Where it was drawn last frame, which is what the pointer is tested
    /// against: this frame's position is not known until it has been laid out.
    frame: Bounds,
}

/// What persists between frames.
#[derive(Default)]
pub struct Memory {
    windows: HashMap<String, WindowState>,
    /// Windows back to front. A press raises the one it lands on.
    order: Vec<String>,
    scroll: HashMap<u64, f32>,
    /// The widget holding the pointer: a slider being dragged, a title bar.
    active: Option<u64>,
    /// Pointer position when `active` was taken, and the value then.
    drag_from: [f32; 2],
    drag_origin: [f32; 2],
    open_combo: Option<u64>,
    /// The open combo's popup as drawn last frame.
    popup: Option<Bounds>,
    /// Keyed by text, weight and the width it wraps at (`u32::MAX` for none).
    layouts: HashMap<(String, u16, u32), (TextLayout, bool)>,
}

// --- context ---------------------------------------------------------------

/// One frame of UI. Build windows on it, then [`Ctx::finish`] for the scene.
pub struct Ctx<'a> {
    base: Scene,
    popups: Scene,
    text: &'a mut Text,
    mem: &'a mut Memory,
    input: &'a Input,
    scale: f32,
    screen: [f32; 2],
    /// Each window's scene, composed back to front in `finish` so the one
    /// raised last is drawn over the rest.
    windows: Vec<(String, Scene)>,
    /// The topmost window under the pointer, from last frame's layout. Only
    /// it hears the pointer, so a window drawn over another takes its clicks.
    hot: Option<String>,
    /// The pointer is over last frame's open popup, which sits above every
    /// window and takes the pointer from all of them.
    over_popup: bool,
    popup_drawn: Option<Bounds>,
}

impl<'a> Ctx<'a> {
    pub fn new(
        text: &'a mut Text,
        mem: &'a mut Memory,
        input: &'a Input,
        screen: [f32; 2],
        scale: f32,
    ) -> Self {
        for (_, used) in mem.layouts.values_mut() {
            *used = false;
        }
        let over_popup = input
            .pointer
            .is_some_and(|p| mem.popup.is_some_and(|b| b.contains(p)));
        let hot = match (input.pointer, over_popup) {
            (Some(p), false) => mem
                .order
                .iter()
                .rev()
                .find(|t| mem.windows[*t].frame.contains(p))
                .cloned(),
            _ => None,
        };
        Self {
            base: Scene::new(),
            popups: Scene::new(),
            text,
            mem,
            input,
            scale,
            screen,
            windows: Vec::new(),
            hot,
            over_popup,
            popup_drawn: None,
        }
    }

    /// The window's size in points, which egui called the viewport rect.
    pub fn screen(&self) -> [f32; 2] {
        self.screen
    }

    pub fn window(&mut self, title: &str) -> Window {
        Window {
            title: title.to_string(),
            default_pos: [16.0, 16.0],
            default_size: None,
            resizable: false,
        }
    }

    /// A full-width strip along the top edge: no title bar, nothing to drag,
    /// and it never claims the pointer, so a click over it lands on whatever
    /// is underneath.
    pub fn top_strip(&mut self, add: impl FnOnce(&mut Ui)) {
        let start = self.base.primitives.len();
        let width = self.screen[0];
        let mut ui = Ui::new(
            self,
            id_of("top_strip"),
            STRIP_PAD,
            width - 2.0 * STRIP_PAD[0],
        );
        add(&mut ui);
        let height = ui.measured()[1] + 2.0 * STRIP_PAD[1];
        // The fill goes under the content it holds.
        self.base.primitives.insert(
            start,
            nespaint::Primitive::Quad(Quad::new(
                Bounds::new(0.0, 0.0, width, height),
                Corners::SQUARE,
                Fill::solid(STRIP_FILL),
            )),
        );
    }

    /// A small box centred at the top edge, `width` points wide: a passing
    /// notice rather than a panel. Like [`Ctx::top_strip`] it never claims
    /// the pointer.
    pub fn top_banner(&mut self, width: f32, add: impl FnOnce(&mut Ui)) {
        let start = self.base.primitives.len();
        let x = ((self.screen[0] - width) / 2.0).max(0.0);
        let top = 12.0;
        let mut ui = Ui::new(
            self,
            id_of("top_banner"),
            [x + PAD, top + PAD],
            width - 2.0 * PAD,
        );
        add(&mut ui);
        let height = ui.measured()[1] + 2.0 * PAD;
        self.base.primitives.insert(
            start,
            nespaint::Primitive::Quad(Quad::new(
                Bounds::new(x, top, width, height),
                Corners::circular(6.0),
                Fill::solid(WINDOW_FILL),
            )),
        );
    }

    /// Everything drawn this frame: windows back to front, then popups.
    pub fn finish(mut self) -> Scene {
        // A press anywhere but the popup or its own button closes it; the
        // button toggles it on release, and closing it here first would only
        // have that reopen it.
        if self.input.pressed
            && !self.over_popup
            && self.mem.open_combo.is_some()
            && self.mem.active != self.mem.open_combo
        {
            self.mem.open_combo = None;
        }
        self.mem.popup = self.popup_drawn;
        // Let go only once this frame's widgets have seen the release: a
        // click is a press on one frame and a release on a later one, and the
        // release is what a button answers to.
        if !self.input.down {
            self.mem.active = None;
        }
        self.mem.layouts.retain(|_, (_, used)| *used);
        // Windows not shown this frame drop out of the stacking, so a panel
        // that has gone cannot shadow the pointer from where it used to be.
        let shown: Vec<&String> = self.windows.iter().map(|(t, _)| t).collect();
        self.mem.order.retain(|t| shown.contains(&t));
        let mut scene = std::mem::take(&mut self.base);
        for title in &self.mem.order {
            if let Some((_, s)) = self.windows.iter_mut().find(|(t, _)| t == title) {
                scene.primitives.append(&mut s.primitives);
            }
        }
        scene.primitives.append(&mut self.popups.primitives);
        scene
    }

    fn layout(&mut self, s: &str, weight: u16, wrap: Option<f32>) -> &TextLayout {
        let key = (s.to_string(), weight, wrap.map_or(u32::MAX, f32::to_bits));
        let (text, scale) = (&mut *self.text, self.scale);
        let entry = self.mem.layouts.entry(key).or_insert_with(|| {
            let mut style = TextStyle::new(FONT, weight, TEXT_SIZE);
            style.single_line = wrap.is_none();
            (text.layout(s, &style, wrap, scale), false)
        });
        entry.1 = true;
        &entry.0
    }

    fn measure(&mut self, s: &str, weight: u16) -> f32 {
        self.layout(s, weight, None).width
    }

    fn paint_text(&mut self, layer: Layer, s: &str, weight: u16, at: [f32; 2], color: Rgba) {
        self.paint_wrapped(layer, s, weight, None, at, color);
    }

    fn paint_wrapped(
        &mut self,
        layer: Layer,
        s: &str,
        weight: u16,
        wrap: Option<f32>,
        at: [f32; 2],
        color: Rgba,
    ) {
        // Centre a single line on the row: `at` is the row's top-left, and
        // the row is LINE tall. Wrapped text starts at the top.
        let key = (s.to_string(), weight, wrap.map_or(u32::MAX, f32::to_bits));
        self.layout(s, weight, wrap);
        let layout = &self.mem.layouts[&key].0;
        let y = at[1] + ((LINE - layout.height) / 2.0).max(0.0);
        let scene = match layer {
            Layer::Base => &mut self.base,
            Layer::Popup => &mut self.popups,
        };
        self.text.paint(scene, layout, [at[0], y], color);
    }

    fn scene(&mut self, layer: Layer) -> &mut Scene {
        match layer {
            Layer::Base => &mut self.base,
            Layer::Popup => &mut self.popups,
        }
    }

    fn hovered(&self, b: Bounds) -> bool {
        self.input.pointer.is_some_and(|p| b.contains(p))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layer {
    Base,
    Popup,
}

/// A small downward triangle as four stacked bars; there is no path primitive.
fn chevron(scene: &mut Scene, centre: [f32; 2], color: Rgba) {
    for (i, w) in [7.0, 5.0, 3.0, 1.0].into_iter().enumerate() {
        let y = centre[1] - 2.0 + i as f32;
        scene.quad(Quad::new(
            Bounds::new(centre[0] - w / 2.0, y, w, 1.0),
            Corners::SQUARE,
            Fill::solid(color),
        ));
    }
}

fn id_of(parts: impl Hash) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

// --- windows ---------------------------------------------------------------

pub struct Window {
    title: String,
    default_pos: [f32; 2],
    default_size: Option<[f32; 2]>,
    resizable: bool,
}

impl Window {
    pub fn default_pos(mut self, p: [f32; 2]) -> Self {
        self.default_pos = p;
        self
    }

    pub fn default_size(mut self, s: [f32; 2]) -> Self {
        self.default_size = Some(s);
        self
    }

    pub fn resizable(mut self, r: bool) -> Self {
        self.resizable = r;
        self
    }

    pub fn show(self, ctx: &mut Ctx, add: impl FnOnce(&mut Ui)) {
        let mut st = *ctx
            .mem
            .windows
            .entry(self.title.clone())
            .or_insert(WindowState {
                pos: self.default_pos,
                content: [120.0, 0.0],
                size: None,
                collapsed: false,
                frame: Bounds::default(),
            });
        if !ctx.mem.order.contains(&self.title) {
            ctx.mem.order.push(self.title.clone());
        }
        let wid = id_of(("window", &self.title));
        let hot = ctx.hot.as_deref() == Some(self.title.as_str());
        if hot && ctx.input.pressed {
            ctx.mem.order.retain(|t| *t != self.title);
            ctx.mem.order.push(self.title.clone());
        }
        // Drawn into a scene of its own, stacked in `finish`.
        let outer = std::mem::take(&mut ctx.base);

        // Width is the content's, or the hand-set size for a resizable window.
        let title_w = ctx.measure(&self.title, 600) + 2.0 * PAD + 14.0;
        let (resizable, default_size) = (self.resizable, self.default_size);
        let geometry = |st: &WindowState| {
            let fixed = if resizable {
                st.size.or(default_size)
            } else {
                None
            };
            let inner_w = fixed
                .map_or(st.content[0], |s| s[0] - 2.0 * PAD)
                .max(title_w - 2.0 * PAD);
            let body_h = if st.collapsed {
                0.0
            } else {
                fixed.map_or(st.content[1], |s| s[1] - TITLE_H - 2.0 * PAD) + 2.0 * PAD
            };
            (
                fixed,
                inner_w,
                body_h,
                Bounds::new(st.pos[0], st.pos[1], inner_w + 2.0 * PAD, TITLE_H + body_h),
            )
        };
        let (fixed, inner_w, body_h, frame) = geometry(&st);

        // The frame, then the title bar.
        ctx.base.quad(
            Quad::new(frame, Corners::circular(6.0), Fill::solid(WINDOW_FILL))
                .bordered(1.0, Fill::solid(WINDOW_EDGE)),
        );
        let title = Bounds::new(frame.origin[0], frame.origin[1], frame.size[0], TITLE_H);
        ctx.base.quad(Quad::new(
            title.inset(1.0),
            Corners::each(
                [
                    5.0,
                    5.0,
                    if st.collapsed { 5.0 } else { 0.0 },
                    if st.collapsed { 5.0 } else { 0.0 },
                ],
                2.0,
            ),
            Fill::solid(TITLE_FILL),
        ));
        let marker = if st.collapsed { "+" } else { "−" };
        ctx.paint_text(
            Layer::Base,
            marker,
            500,
            [title.origin[0] + PAD, title.origin[1] + 2.5],
            WEAK,
        );
        ctx.paint_text(
            Layer::Base,
            &self.title,
            600,
            [title.origin[0] + PAD + 14.0, title.origin[1] + 2.5],
            TEXT,
        );

        // Drag the title bar to move; click it without moving to collapse.
        if ctx.input.pressed && hot && ctx.hovered(title) && ctx.mem.active.is_none() {
            ctx.mem.active = Some(wid);
            ctx.mem.drag_from = ctx.input.pointer.unwrap();
            ctx.mem.drag_origin = st.pos;
        }
        if ctx.mem.active == Some(wid)
            && let Some(p) = ctx.input.pointer
        {
            let d = [p[0] - ctx.mem.drag_from[0], p[1] - ctx.mem.drag_from[1]];
            st.pos = [ctx.mem.drag_origin[0] + d[0], ctx.mem.drag_origin[1] + d[1]];
            if ctx.input.released && d[0].abs() < 3.0 && d[1].abs() < 3.0 {
                st.collapsed = !st.collapsed;
            }
        }

        if !st.collapsed {
            let body = Bounds::new(
                frame.origin[0] + PAD,
                frame.origin[1] + TITLE_H + PAD,
                inner_w,
                body_h - 2.0 * PAD,
            );
            let clip = fixed.is_some();
            if clip {
                ctx.base.push_clip(body);
            }
            let screen_right = ctx.screen[0] - PAD;
            let mut ui = Ui::new(ctx, wid, [body.origin[0], body.origin[1]], inner_w);
            ui.hot = hot;
            // A sized window wraps its text at its own edge. One sized by its
            // content cannot, or it would never grow past its first width;
            // it wraps at the screen's instead, so it never runs off it.
            if fixed.is_none() {
                ui.wrap_right = screen_right.max(body.origin[0] + inner_w);
            }
            add(&mut ui);
            let measured = ui.measured();
            if clip {
                ctx.base.pop_clip();
            }
            st.content = measured;

            // A resize grip in the corner.
            if self.resizable {
                let grip = Bounds::new(
                    frame.origin[0] + frame.size[0] - 12.0,
                    frame.origin[1] + frame.size[1] - 12.0,
                    12.0,
                    12.0,
                );
                let gid = id_of(("grip", &self.title));
                ctx.base.quad(Quad::new(
                    grip.inset(3.0),
                    Corners::circular(1.5),
                    Fill::solid(WEAK.with_alpha(0.5)),
                ));
                if ctx.input.pressed && hot && ctx.hovered(grip) && ctx.mem.active.is_none() {
                    ctx.mem.active = Some(gid);
                    ctx.mem.drag_from = ctx.input.pointer.unwrap();
                    ctx.mem.drag_origin = frame.size;
                }
                if ctx.mem.active == Some(gid)
                    && let Some(p) = ctx.input.pointer
                {
                    st.size = Some([
                        (ctx.mem.drag_origin[0] + p[0] - ctx.mem.drag_from[0]).max(title_w),
                        (ctx.mem.drag_origin[1] + p[1] - ctx.mem.drag_from[1]).max(TITLE_H + 40.0),
                    ]);
                }
            }
        }

        let mine = std::mem::replace(&mut ctx.base, outer);
        ctx.windows.push((self.title.clone(), mine));
        // Where it will be next frame, from what this one measured and moved.
        st.frame = geometry(&st).3;
        ctx.mem.windows.insert(self.title, st);
    }
}

// --- text ------------------------------------------------------------------

/// A label with a colour, like egui's `RichText`.
#[derive(Clone)]
pub struct RichText {
    text: String,
    color: Option<Rgba>,
}

impl RichText {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            color: None,
        }
    }

    pub fn color(mut self, c: Rgba) -> Self {
        self.color = Some(c);
        self
    }

    /// Secondary text: the dimmer colour, like egui's `weak`.
    pub fn weak(self) -> Self {
        self.color(WEAK)
    }
}

impl From<String> for RichText {
    fn from(s: String) -> Self {
        Self::new(s)
    }
}

impl From<&str> for RichText {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

// --- widgets ---------------------------------------------------------------

/// What a widget did this frame.
pub struct Response {
    clicked: bool,
    changed: bool,
    hovered: bool,
}

impl Response {
    pub fn clicked(&self) -> bool {
        self.clicked
    }

    pub fn changed(&self) -> bool {
        self.changed
    }

    /// While hovered, `text` in a box beside the pointer, over everything.
    ///
    /// Takes the `Ui` because a response here is plain data rather than a
    /// handle back into the context, as egui's is.
    pub fn on_hover_text(self, ui: &mut Ui, text: &str) -> Self {
        if self.hovered {
            ui.ctx.tooltip(text);
        }
        self
    }
}

/// Values a slider can drive.
pub trait SliderValue: Copy + PartialEq {
    fn to_f64(self) -> f64;
    fn from_f64(v: f64) -> Self;
    fn format(self) -> String;
}

impl SliderValue for f64 {
    fn to_f64(self) -> f64 {
        self
    }
    fn from_f64(v: f64) -> Self {
        v
    }
    fn format(self) -> String {
        if self.abs() >= 100.0 {
            format!("{self:.0}")
        } else {
            format!("{self:.2}")
        }
    }
}

impl SliderValue for u32 {
    fn to_f64(self) -> f64 {
        self as f64
    }
    fn from_f64(v: f64) -> Self {
        v.round().max(0.0) as u32
    }
    fn format(self) -> String {
        self.to_string()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Flow {
    Down,
    Right,
    /// Right to left from the right edge, as egui's `right_to_left`.
    Left,
}

/// Where widgets go. Mirrors the part of `egui::Ui` the overlay used.
pub struct Ui<'c, 'a> {
    ctx: &'c mut Ctx<'a>,
    id: u64,
    counter: u64,
    layer: Layer,
    origin: [f32; 2],
    width: f32,
    /// Next free point, for `Down` the left edge of the next row.
    cursor: [f32; 2],
    flow: Flow,
    /// Tallest thing in the current row, for `Right` and `Left`.
    row_h: f32,
    /// Right edge, for `Left`.
    right: f32,
    max: [f32; 2],
    enabled: bool,
    /// Whether the pointer is over this `Ui`'s window and nothing above it.
    hot: bool,
    /// Where text in a column wraps.
    wrap_right: f32,
}

impl<'c, 'a> Ui<'c, 'a> {
    fn new(ctx: &'c mut Ctx<'a>, id: u64, origin: [f32; 2], width: f32) -> Self {
        Self {
            ctx,
            id,
            counter: 0,
            layer: Layer::Base,
            origin,
            width,
            cursor: origin,
            flow: Flow::Down,
            row_h: 0.0,
            right: origin[0] + width,
            max: origin,
            enabled: true,
            hot: true,
            wrap_right: origin[0] + width,
        }
    }

    /// Whether the pointer over `b` is over this widget and not over
    /// something drawn above it. A popup is above everything.
    fn reachable(&self, b: Bounds) -> bool {
        self.ctx.hovered(b) && (self.layer == Layer::Popup || (self.hot && !self.ctx.over_popup))
    }

    /// Content size so far, measured from the origin.
    fn measured(&self) -> [f32; 2] {
        [self.max[0] - self.origin[0], self.max[1] - self.origin[1]]
    }

    fn next_id(&mut self, label: &str) -> u64 {
        self.counter += 1;
        id_of((self.id, label, self.counter))
    }

    fn allocate(&mut self, w: f32, h: f32) -> Bounds {
        let b = match self.flow {
            Flow::Down => {
                let b = Bounds::new(self.cursor[0], self.cursor[1], w, h);
                self.cursor[1] += h + SPACING;
                b
            }
            Flow::Right => {
                let b = Bounds::new(self.cursor[0], self.cursor[1], w, h);
                self.cursor[0] += w + SPACING;
                self.row_h = self.row_h.max(h);
                b
            }
            Flow::Left => {
                self.right -= w;
                let b = Bounds::new(self.right, self.cursor[1], w, h);
                self.right -= SPACING;
                self.row_h = self.row_h.max(h);
                b
            }
        };
        self.max[0] = self.max[0].max(b.origin[0] + b.size[0]);
        self.max[1] = self.max[1].max(b.origin[1] + b.size[1]);
        b
    }

    fn scene(&mut self) -> &mut Scene {
        self.ctx.scene(self.layer)
    }

    fn interact(&mut self, b: Bounds, id: u64) -> (bool, bool) {
        let hovered = self.enabled && self.reachable(b);
        if hovered && self.ctx.input.pressed && self.ctx.mem.active.is_none() {
            self.ctx.mem.active = Some(id);
        }
        let clicked = hovered && self.ctx.input.released && self.ctx.mem.active == Some(id);
        (hovered, clicked)
    }

    pub fn label(&mut self, text: impl Into<RichText>) -> Response {
        let t = text.into();
        let color = if self.enabled {
            t.color.unwrap_or(TEXT)
        } else {
            DISABLED
        };
        // Wrapped in a column, at the space left to the wrap edge; a label in
        // a row stays on one line, as its neighbours are laid out beside it.
        let wrap = match self.flow {
            Flow::Down => Some((self.wrap_right - self.cursor[0]).max(40.0)),
            Flow::Right | Flow::Left => None,
        };
        let (w, h) = {
            let l = self.ctx.layout(&t.text, 400, wrap);
            (l.width, l.height.max(LINE))
        };
        let b = self.allocate(w, h);
        let layer = self.layer;
        self.ctx
            .paint_wrapped(layer, &t.text, 400, wrap, b.origin, color);
        let hovered = self.reachable(b);
        Response {
            clicked: false,
            changed: false,
            hovered,
        }
    }

    pub fn separator(&mut self) {
        let w = self.width;
        let b = self.allocate(w, 1.0);
        self.scene()
            .quad(Quad::new(b, Corners::SQUARE, Fill::solid(WINDOW_EDGE)));
    }

    pub fn add_space(&mut self, h: f32) {
        match self.flow {
            Flow::Down => self.cursor[1] += h,
            Flow::Right => self.cursor[0] += h,
            Flow::Left => self.right -= h,
        }
    }

    pub fn horizontal(&mut self, add: impl FnOnce(&mut Ui)) {
        let (flow, row_h, right) = (self.flow, self.row_h, self.right);
        self.flow = Flow::Right;
        self.row_h = 0.0;
        self.right = self.origin[0] + self.width;
        add(self);
        self.cursor[0] = self.origin[0];
        self.cursor[1] += self.row_h + SPACING;
        (self.flow, self.row_h, self.right) = (flow, row_h, right);
    }

    /// Inside a `horizontal`: lay out from the right edge leftward.
    pub fn right_to_left(&mut self, add: impl FnOnce(&mut Ui)) {
        let flow = self.flow;
        self.flow = Flow::Left;
        add(self);
        self.flow = flow;
    }

    pub fn add_enabled_ui(&mut self, enabled: bool, add: impl FnOnce(&mut Ui)) {
        let was = self.enabled;
        self.enabled &= enabled;
        add(self);
        self.enabled = was;
    }

    pub fn button(&mut self, label: &str) -> Response {
        let id = self.next_id(label);
        let w = self.ctx.measure(label, 500) + 14.0;
        let b = self.allocate(w, WIDGET_H);
        let (hovered, clicked) = self.interact(b, id);
        let fill = if !self.enabled {
            CONTROL.with_alpha(0.4)
        } else if hovered && self.ctx.input.down {
            CONTROL_ACTIVE
        } else if hovered {
            CONTROL_HOVER
        } else {
            CONTROL
        };
        self.scene()
            .quad(Quad::new(b, Corners::circular(4.0), Fill::solid(fill)));
        let color = if self.enabled { TEXT } else { DISABLED };
        let layer = self.layer;
        self.ctx.paint_text(
            layer,
            label,
            500,
            [b.origin[0] + 7.0, b.origin[1] + (WIDGET_H - LINE) / 2.0],
            color,
        );
        Response {
            clicked,
            changed: false,
            hovered,
        }
    }

    /// A bar filled to `fraction` (0 to 1) across the row.
    pub fn progress(&mut self, fraction: f32) {
        let w = self.width;
        let b = self.allocate(w, 6.0);
        self.scene()
            .quad(Quad::new(b, Corners::circular(3.0), Fill::solid(CONTROL)));
        let filled = Bounds::new(b.origin[0], b.origin[1], w * fraction.clamp(0.0, 1.0), 6.0);
        self.scene().quad(Quad::new(
            filled,
            Corners::circular(3.0),
            Fill::solid(ACCENT),
        ));
    }

    pub fn add_enabled_button(&mut self, enabled: bool, label: &str) -> Response {
        let was = self.enabled;
        self.enabled &= enabled;
        let r = self.button(label);
        self.enabled = was;
        r
    }

    pub fn checkbox(&mut self, value: &mut bool, label: &str) -> Response {
        let id = self.next_id(label);
        let w = 14.0 + 6.0 + self.ctx.measure(label, 400);
        let b = self.allocate(w, WIDGET_H);
        let (hovered, clicked) = self.interact(b, id);
        if clicked {
            *value = !*value;
        }
        let bx = Bounds::new(b.origin[0], b.origin[1] + 2.0, 14.0, 14.0);
        let fill = if *value {
            ACCENT
        } else if hovered {
            CONTROL_HOVER
        } else {
            CONTROL
        };
        self.scene()
            .quad(Quad::new(bx, Corners::circular(3.0), Fill::solid(fill)));
        if *value {
            self.scene().quad(Quad::new(
                bx.inset(4.0),
                Corners::circular(1.0),
                Fill::solid(Rgba::grey8(255)),
            ));
        }
        let layer = self.layer;
        let color = if self.enabled { TEXT } else { DISABLED };
        self.ctx.paint_text(
            layer,
            label,
            400,
            [b.origin[0] + 20.0, b.origin[1] + (WIDGET_H - LINE) / 2.0],
            color,
        );
        Response {
            clicked,
            changed: clicked,
            hovered,
        }
    }

    /// A horizontal slider over `range`, its value, then `text`.
    pub fn slider<T: SliderValue>(
        &mut self,
        value: &mut T,
        range: RangeInclusive<T>,
        text: &str,
    ) -> Response {
        let id = self.next_id(text);
        let readout = value.format();
        let rw = self.ctx.measure(&readout, 400).max(36.0);
        let tw = self.ctx.measure(text, 400);
        let b = self.allocate(SLIDER_W + 6.0 + rw + 6.0 + tw, WIDGET_H);
        let track = Bounds::new(b.origin[0], b.origin[1], SLIDER_W, WIDGET_H);
        let (hovered, _) = self.interact(track, id);
        let (lo, hi) = (range.start().to_f64(), range.end().to_f64());
        let before = *value;
        if self.enabled
            && self.ctx.mem.active == Some(id)
            && let Some(p) = self.ctx.input.pointer
        {
            let t = ((p[0] - track.origin[0] - 6.0) / (SLIDER_W - 12.0)).clamp(0.0, 1.0) as f64;
            *value = T::from_f64(lo + t * (hi - lo));
        }
        let t = if hi > lo {
            ((value.to_f64() - lo) / (hi - lo)).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        let rail = Bounds::new(
            track.origin[0],
            track.origin[1] + WIDGET_H / 2.0 - 2.0,
            SLIDER_W,
            4.0,
        );
        self.scene().quad(Quad::new(
            rail,
            Corners::circular(2.0),
            Fill::solid(CONTROL),
        ));
        let filled = Bounds::new(
            rail.origin[0],
            rail.origin[1],
            6.0 + t * (SLIDER_W - 12.0),
            4.0,
        );
        let fill = if self.enabled { ACCENT } else { CONTROL };
        self.scene()
            .quad(Quad::new(filled, Corners::circular(2.0), Fill::solid(fill)));
        let knob_c = [
            track.origin[0] + 6.0 + t * (SLIDER_W - 12.0),
            track.origin[1] + WIDGET_H / 2.0,
        ];
        let knob = Bounds::new(knob_c[0] - 6.0, knob_c[1] - 6.0, 12.0, 12.0);
        let knob_fill = if hovered || self.ctx.mem.active == Some(id) {
            Rgba::grey8(255)
        } else {
            Rgba::grey8(210)
        };
        let knob_fill = if self.enabled { knob_fill } else { DISABLED };
        self.scene().quad(Quad::new(
            knob,
            Corners::circular(6.0),
            Fill::solid(knob_fill),
        ));
        let layer = self.layer;
        let color = if self.enabled { TEXT } else { DISABLED };
        let ty = b.origin[1] + (WIDGET_H - LINE) / 2.0;
        self.ctx.paint_text(
            layer,
            &readout,
            400,
            [track.origin[0] + SLIDER_W + 6.0, ty],
            color,
        );
        self.ctx.paint_text(
            layer,
            text,
            400,
            [track.origin[0] + SLIDER_W + 6.0 + rw + 6.0, ty],
            color,
        );
        Response {
            clicked: false,
            changed: *value != before,
            hovered,
        }
    }

    /// A drop-down: `selected` on the button, `options` in a popup below it
    /// while open, `label` beside it — egui's `ComboBox::from_label`.
    pub fn combo(&mut self, label: &str, selected: &str, options: impl FnOnce(&mut Ui)) {
        let id = self.next_id(label);
        let w = (self.ctx.measure(selected, 400) + 30.0).max(90.0);
        let lw = self.ctx.measure(label, 400);
        let flow = self.flow;
        let row = self.allocate(w + 6.0 + lw, WIDGET_H);
        let b = Bounds::new(row.origin[0], row.origin[1], w, WIDGET_H);
        let (hovered, clicked) = self.interact(b, id);
        if clicked {
            self.ctx.mem.open_combo = if self.ctx.mem.open_combo == Some(id) {
                None
            } else {
                Some(id)
            };
        }
        let open = self.ctx.mem.open_combo == Some(id);
        let fill = if open {
            CONTROL_ACTIVE
        } else if hovered {
            CONTROL_HOVER
        } else {
            CONTROL
        };
        self.scene()
            .quad(Quad::new(b, Corners::circular(4.0), Fill::solid(fill)));
        let layer = self.layer;
        let ty = b.origin[1] + (WIDGET_H - LINE) / 2.0;
        let color = if self.enabled { TEXT } else { DISABLED };
        self.ctx
            .paint_text(layer, selected, 400, [b.origin[0] + 7.0, ty], color);
        chevron(
            self.scene(),
            [b.origin[0] + w - 11.0, b.origin[1] + WIDGET_H / 2.0],
            WEAK,
        );
        self.ctx
            .paint_text(layer, label, 400, [b.origin[0] + w + 6.0, ty], color);
        let _ = flow;

        if open {
            // Options into the popup layer, under the button, over everything.
            let origin = [b.origin[0] + 4.0, b.origin[1] + WIDGET_H + 6.0];
            let start = self.ctx.popups.primitives.len();
            let mut pop = Ui::new(self.ctx, id, origin, w.max(120.0) - 8.0);
            pop.layer = Layer::Popup;
            options(&mut pop);
            let size = pop.measured();
            let frame = Bounds::new(
                b.origin[0],
                b.origin[1] + WIDGET_H + 2.0,
                w.max(120.0),
                size[1] + 8.0,
            );
            // The frame goes under the options it holds.
            self.ctx.popups.primitives.insert(
                start,
                nespaint::Primitive::Quad(
                    Quad::new(frame, Corners::circular(5.0), Fill::solid(Rgba::grey8(22)))
                        .bordered(1.0, Fill::solid(WINDOW_EDGE)),
                ),
            );
            self.ctx.popup_drawn = Some(frame);
        }
    }

    /// One option in a combo's popup; picking it sets `current` and closes it.
    pub fn selectable_value<T: PartialEq + Copy>(
        &mut self,
        current: &mut T,
        value: T,
        label: &str,
    ) -> Response {
        let id = self.next_id(label);
        // The full width in a list, as a combo's options are; its own width in
        // a row, where it sits beside others.
        let w = match self.flow {
            Flow::Down => self.width,
            Flow::Right | Flow::Left => self.ctx.measure(label, 400) + 12.0,
        };
        let b = self.allocate(w, WIDGET_H);
        let (hovered, clicked) = self.interact(b, id);
        let selected = *current == value;
        if clicked {
            *current = value;
            self.ctx.mem.open_combo = None;
        }
        if selected || hovered {
            let fill = if selected {
                ACCENT.with_alpha(0.55)
            } else {
                CONTROL_HOVER
            };
            self.scene()
                .quad(Quad::new(b, Corners::circular(3.0), Fill::solid(fill)));
        }
        let layer = self.layer;
        let color = if self.enabled { TEXT } else { DISABLED };
        self.ctx.paint_text(
            layer,
            label,
            400,
            [b.origin[0] + 6.0, b.origin[1] + (WIDGET_H - LINE) / 2.0],
            color,
        );
        Response {
            clicked,
            changed: clicked && !selected,
            hovered,
        }
    }

    /// A vertically scrolling region filling the rest of a sized window.
    pub fn scroll_area(&mut self, add: impl FnOnce(&mut Ui)) {
        let id = self.next_id("scroll");
        let offset = *self.ctx.mem.scroll.get(&id).unwrap_or(&0.0);
        let top = self.cursor[1];
        let view = Bounds::new(self.origin[0], top, self.width, f32::MAX / 4.0);
        let mut inner = Ui::new(self.ctx, id, [self.origin[0], top - offset], self.width);
        inner.layer = self.layer;
        inner.hot = self.hot;
        inner.wrap_right = self.wrap_right;
        add(&mut inner);
        let content_h = inner.measured()[1];
        // The window's clip is what bounds the view; the scroll range is the
        // content past the window's current height.
        let window_bottom = self.ctx.base_clip_bottom().unwrap_or(top + content_h);
        let visible = (window_bottom - top).max(1.0);
        let max_offset = (content_h - visible).max(0.0);
        let mut next = offset;
        if self.reachable(Bounds::new(view.origin[0], top, self.width, visible)) {
            next -= self.ctx.input.scroll;
        }
        next = next.clamp(0.0, max_offset);
        self.ctx.mem.scroll.insert(id, next);
        self.max[0] = self.max[0].max(self.origin[0] + self.width);
        self.max[1] = self.max[1].max(top + content_h.min(visible));
        self.cursor[1] = top + content_h.min(visible) + SPACING;
    }
}

impl Ctx<'_> {
    /// `text`, wrapped, in a box below and right of the pointer, kept on
    /// screen. Drawn into the popup layer so no window covers it.
    fn tooltip(&mut self, text: &str) {
        let Some(p) = self.input.pointer else { return };
        let mut style = TextStyle::new(FONT, 400, TEXT_SIZE);
        style.single_line = false;
        let layout = self.text.layout(text, &style, Some(TOOLTIP_W), self.scale);
        let size = [layout.width + 2.0 * PAD, layout.height + 2.0 * PAD];
        let x = (p[0] + 12.0).min(self.screen[0] - size[0]).max(0.0);
        let y = (p[1] + 16.0).min(self.screen[1] - size[1]).max(0.0);
        self.popups.quad(
            Quad::new(
                Bounds::new(x, y, size[0], size[1]),
                Corners::circular(5.0),
                Fill::solid(TOOLTIP_FILL),
            )
            .bordered(1.0, Fill::solid(WINDOW_EDGE)),
        );
        self.text
            .paint(&mut self.popups, &layout, [x + PAD, y + PAD], TEXT);
    }

    /// The bottom of the clip the base layer is drawing under, if any.
    fn base_clip_bottom(&self) -> Option<f32> {
        self.base.primitives.iter().rev().find_map(|p| match p {
            nespaint::Primitive::Clip(c) => Some(c.map(|b| b.origin[1] + b.size[1])),
            _ => None,
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nespaint::{Headless, Painter};

    /// The real debug overlay, rendered headless over grey, for looking at:
    /// `target/nespaint/overlay.frameN.png`. Several frames, because window
    /// sizes are measured on the frame before.
    #[test]
    fn overlay_renders() {
        let gpu = Headless::new().expect("a Vulkan device");
        let mut painter = Painter::new(gpu.gpu(), nespaint::headless::FORMAT).unwrap();
        let mut text = Text::geist();
        let mut mem = Memory::default();
        let input = Input::default();
        let mut overlay = crate::debug_overlay::DebugOverlay::new();
        overlay.mode = crate::debug_overlay::OverlayMode::Full;
        let (w, h, scale) = (1280u32, 800u32, 1.5f32);
        let out =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/nespaint");
        std::fs::create_dir_all(&out).unwrap();
        for frame in 0..3 {
            let mut ctx = Ctx::new(
                &mut text,
                &mut mem,
                &input,
                [w as f32 / scale, h as f32 / scale],
                scale,
            );
            overlay.run(&mut ctx, None, None, None);
            let mut scene = Scene::new();
            scene.quad(Quad::new(
                Bounds::new(0.0, 0.0, w as f32, h as f32),
                Corners::SQUARE,
                Fill::solid(Rgba::grey8(90)),
            ));
            scene.primitives.extend(ctx.finish().primitives);
            let f = gpu
                .render(&mut painter, &scene, (Some(&text.atlas), None), w, h, scale)
                .unwrap();
            let file =
                std::fs::File::create(out.join(format!("overlay.frame{frame}.png"))).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.write_header()
                .unwrap()
                .write_image_data(&f.rgba)
                .unwrap();
        }
    }
}

/// Pointer interaction over several frames, as the client delivers it: an
/// event changes `Input`, a frame runs, the frame's edges are cleared.
#[cfg(test)]
mod interaction_tests {
    use super::*;

    struct Rig {
        text: Text,
        mem: Memory,
        input: Input,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                text: Text::geist(),
                mem: Memory::default(),
                input: Input::default(),
            }
        }

        fn frame(&mut self, add: impl FnOnce(&mut Ui)) {
            let mut ctx = Ctx::new(
                &mut self.text,
                &mut self.mem,
                &self.input,
                [800.0, 600.0],
                1.0,
            );
            ctx.window("T").default_pos([0.0, 0.0]).show(&mut ctx, add);
            ctx.finish();
            self.input.end_frame();
        }

        fn point(&mut self, p: [f32; 2]) {
            self.input.pointer = Some(p);
        }

        fn press(&mut self) {
            self.input.down = true;
            self.input.pressed = true;
        }

        fn release(&mut self) {
            self.input.down = false;
            self.input.released = true;
        }
    }

    /// Inside the first widget of a window, which sits at the body's top-left.
    const FIRST: [f32; 2] = [PAD + 4.0, TITLE_H + PAD + WIDGET_H / 2.0];

    #[test]
    fn a_click_released_on_a_later_frame_still_clicks() {
        let mut rig = Rig::new();
        let mut clicked = false;
        rig.frame(|ui| {
            ui.button("Go");
        });
        rig.point(FIRST);
        rig.press();
        rig.frame(|ui| clicked |= ui.button("Go").clicked());
        rig.release();
        rig.frame(|ui| clicked |= ui.button("Go").clicked());
        assert!(clicked);
    }

    #[test]
    fn a_checkbox_toggles_on_a_slow_click() {
        let mut rig = Rig::new();
        let mut on = false;
        for step in 0..3 {
            match step {
                1 => {
                    rig.point(FIRST);
                    rig.press();
                }
                2 => rig.release(),
                _ => {}
            }
            rig.frame(|ui| {
                ui.checkbox(&mut on, "x");
            });
        }
        assert!(on);
    }

    #[test]
    fn dragging_the_title_bar_moves_the_window() {
        let mut rig = Rig::new();
        for step in 0..4 {
            match step {
                1 => {
                    rig.point([30.0, 10.0]);
                    rig.press();
                }
                2 => rig.point([130.0, 60.0]),
                3 => rig.release(),
                _ => {}
            }
            rig.frame(|ui| {
                ui.label("body");
            });
        }
        assert_eq!(rig.mem.windows["T"].pos, [100.0, 50.0]);
        assert!(!rig.mem.windows["T"].collapsed, "a drag is not a click");
    }

    /// Two windows, the second drawn over the first, as the stats window and
    /// the ones below it are. A click on what is on top belongs to it.
    #[test]
    fn a_window_on_top_takes_the_click_from_the_one_under_it() {
        let mut text = Text::geist();
        let mut mem = Memory::default();
        let mut input = Input::default();
        let mut clicked = false;
        let mut frame = |input: &mut Input, clicked: &mut bool| {
            let mut ctx = Ctx::new(&mut text, &mut mem, input, [800.0, 600.0], 1.0);
            ctx.window("under")
                .default_pos([0.0, 0.0])
                .show(&mut ctx, |ui| {
                    for i in 0..20 {
                        ui.label(format!("row {i}"));
                    }
                });
            ctx.window("over")
                .default_pos([0.0, 100.0])
                .show(&mut ctx, |ui| {
                    *clicked |= ui.button("Go").clicked();
                });
            ctx.finish();
            input.end_frame();
        };
        frame(&mut input, &mut clicked);
        input.pointer = Some([FIRST[0], 100.0 + FIRST[1]]);
        input.down = true;
        input.pressed = true;
        frame(&mut input, &mut clicked);
        input.down = false;
        input.released = true;
        frame(&mut input, &mut clicked);
        assert!(clicked);
    }

    /// Pressing the part of a lower window that shows raises it over the one
    /// that covered it, and from then on it takes the pointer there.
    #[test]
    fn a_press_raises_the_window_it_lands_on() {
        fn frame(text: &mut Text, mem: &mut Memory, input: &mut Input) {
            let mut ctx = Ctx::new(text, mem, input, [800.0, 600.0], 1.0);
            ctx.window("under")
                .default_pos([0.0, 0.0])
                .show(&mut ctx, |ui| {
                    for i in 0..20 {
                        ui.label(format!("row {i}"));
                    }
                });
            ctx.window("over")
                .default_pos([0.0, 100.0])
                .show(&mut ctx, |ui| {
                    ui.label("on top");
                });
            ctx.finish();
            input.end_frame();
        }
        let mut text = Text::geist();
        let mut mem = Memory::default();
        let mut input = Input::default();
        frame(&mut text, &mut mem, &mut input);
        assert_eq!(mem.order, ["under", "over"]);
        input.pointer = Some([10.0, 10.0]);
        input.down = true;
        input.pressed = true;
        frame(&mut text, &mut mem, &mut input);
        assert_eq!(mem.order, ["over", "under"]);
    }

    #[test]
    fn a_combo_option_is_picked_through_its_popup() {
        let mut rig = Rig::new();
        let mut v = 0u32;
        let mut step = |rig: &mut Rig, v: &mut u32| {
            rig.frame(|ui| {
                ui.combo("pick", "choice", |ui| {
                    ui.selectable_value(v, 0, "zero");
                    ui.selectable_value(v, 1, "one");
                })
            })
        };
        step(&mut rig, &mut v);
        // Open it.
        rig.point(FIRST);
        rig.press();
        step(&mut rig, &mut v);
        rig.release();
        step(&mut rig, &mut v);
        assert!(rig.mem.open_combo.is_some());
        // The second option, in the popup below the button.
        let second = [
            FIRST[0],
            TITLE_H + PAD + WIDGET_H + 6.0 + WIDGET_H + SPACING + WIDGET_H / 2.0,
        ];
        rig.point(second);
        step(&mut rig, &mut v);
        rig.press();
        step(&mut rig, &mut v);
        rig.release();
        step(&mut rig, &mut v);
        assert_eq!(v, 1);
        assert!(rig.mem.open_combo.is_none());
    }

    /// Text in a window with a set size wraps at the window's edge rather
    /// than running past it.
    #[test]
    fn a_long_label_wraps_in_a_sized_window() {
        let mut text = Text::geist();
        let mut mem = Memory::default();
        let input = Input::default();
        let long = "The hub decides within this. The box allows up to 20000 kbps; a client can lower that, never raise it.";
        for _ in 0..2 {
            let mut ctx = Ctx::new(&mut text, &mut mem, &input, [800.0, 600.0], 1.0);
            ctx.window("w")
                .resizable(true)
                .default_size([200.0, 300.0])
                .show(&mut ctx, |ui| {
                    ui.label(long);
                });
            ctx.finish();
        }
        let content = mem.windows["w"].content;
        assert!(content[0] <= 200.0 - 2.0 * PAD, "{content:?}");
        assert!(content[1] > 2.0 * LINE, "{content:?}");
    }

    #[test]
    fn dragging_a_slider_moves_its_value() {
        let mut rig = Rig::new();
        let mut v = 0.0f64;
        for step in 0..3 {
            match step {
                1 => {
                    rig.point(FIRST);
                    rig.press();
                }
                2 => rig.point([PAD + SLIDER_W, FIRST[1]]),
                _ => {}
            }
            rig.frame(|ui| {
                ui.slider(&mut v, 0.0..=1.0, "v");
            });
        }
        assert!(v > 0.9, "{v}");
    }
}
