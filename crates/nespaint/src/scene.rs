//! What gets drawn, as plain data.
//!
//! This is the seam 0069 calls the portable layer: every primitive is a
//! `#[repr(C)]` POD struct that the shaders read as-is from a structured
//! buffer. Nothing here knows about Vulkan, and a second backend would read the
//! same bytes.
//!
//! Units are **logical points**, top-left origin, +Y down. The painter
//! multiplies by the scale factor, so a scene written for a 2× display renders
//! at 2× without being rewritten.
//!
//! Every struct is laid out in whole 16-byte slots, so its bytes are the same
//! under std430 and scalar layout and the shader side cannot drift from this
//! one by an alignment rule. The size asserts at the bottom hold that.
//!
//! Colours are **straight-alpha, sRGB-encoded**, and are blended in that
//! encoding rather than in linear light. That is what the reference we are
//! matching does (CoreGraphics composites window content in device RGB), and a
//! gradient from `#202020` to `#161616` has to come out as those numbers.

use bytemuck::{Pod, Zeroable};

/// A rectangle in points.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct Bounds {
    pub origin: [f32; 2],
    pub size: [f32; 2],
}

impl Bounds {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            origin: [x, y],
            size: [w, h],
        }
    }

    /// Shrink every edge by `by`. A negative `by` grows it.
    pub fn inset(self, by: f32) -> Self {
        Self::new(
            self.origin[0] + by,
            self.origin[1] + by,
            self.size[0] - 2.0 * by,
            self.size[1] - 2.0 * by,
        )
    }

    pub fn contains(&self, p: [f32; 2]) -> bool {
        p[0] >= self.origin[0]
            && p[1] >= self.origin[1]
            && p[0] < self.origin[0] + self.size[0]
            && p[1] < self.origin[1] + self.size[1]
    }

    pub fn offset(self, dx: f32, dy: f32) -> Self {
        Self::new(
            self.origin[0] + dx,
            self.origin[1] + dy,
            self.size[0],
            self.size[1],
        )
    }
}

/// How a corner is rounded.
///
/// `radius` is how far along each edge the curve starts. `exponent` is the
/// superellipse exponent of the curve between those two points: `2.0` is a
/// circular arc, and larger values hold the straight edge longer before
/// turning — the "continuous" corner macOS draws. Measured on the reference,
/// a circle misses the panel's corner by 2.4 px RMS and a superellipse of
/// exponent 3.6 by 0.7 px, so this is not a nicety.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct Corners {
    /// Top-left, top-right, bottom-right, bottom-left.
    pub radii: [f32; 4],
    pub exponent: f32,
    _pad: [f32; 3],
}

impl Corners {
    pub const SQUARE: Self = Self::circular(0.0);

    pub const fn circular(r: f32) -> Self {
        Self::continuous(r, 2.0)
    }

    pub const fn continuous(r: f32, exponent: f32) -> Self {
        Self::each([r; 4], exponent)
    }

    /// Top-left, top-right, bottom-right, bottom-left.
    pub const fn each(radii: [f32; 4], exponent: f32) -> Self {
        Self {
            radii,
            exponent,
            _pad: [0.0; 3],
        }
    }

    /// The corners of the shape `by` points inside this one, which is what a
    /// border's inner edge is.
    pub fn inset(self, by: f32) -> Self {
        Self {
            radii: self.radii.map(|r| (r - by).max(0.0)),
            ..self
        }
    }
}

impl Default for Corners {
    fn default() -> Self {
        Self::SQUARE
    }
}

/// Straight-alpha sRGB, each channel 0–1.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct Rgba(pub [f32; 4]);

impl Rgba {
    pub const TRANSPARENT: Self = Self([0.0; 4]);

    /// From 8-bit channels, which is how the reference is measured.
    pub const fn rgb8(r: u8, g: u8, b: u8) -> Self {
        Self([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0])
    }

    pub const fn grey8(v: u8) -> Self {
        Self::rgb8(v, v, v)
    }

    pub const fn with_alpha(self, a: f32) -> Self {
        let [r, g, b, _] = self.0;
        Self([r, g, b, a])
    }
}

/// A linear gradient across a shape, or a solid colour when both ends agree.
///
/// `from` and `to` are in the shape's own unit square — `[0, 0]` its top-left,
/// `[1, 1]` its bottom-right — so a gradient survives the shape moving.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct Fill {
    pub start: Rgba,
    pub end: Rgba,
    pub from: [f32; 2],
    pub to: [f32; 2],
}

impl Fill {
    pub const fn solid(c: Rgba) -> Self {
        Self {
            start: c,
            end: c,
            from: [0.0, 0.0],
            to: [0.0, 1.0],
        }
    }

    /// Top edge to bottom edge.
    pub const fn vertical(top: Rgba, bottom: Rgba) -> Self {
        Self {
            start: top,
            end: bottom,
            from: [0.0, 0.0],
            to: [0.0, 1.0],
        }
    }

    pub const fn between(start: Rgba, end: Rgba, from: [f32; 2], to: [f32; 2]) -> Self {
        Self {
            start,
            end,
            from,
            to,
        }
    }
}

/// A filled, optionally bordered, rounded rectangle. Circles and pills are
/// quads whose radius is half their short side.
///
/// The border is drawn *inside* `bounds`, so a bordered quad and an unbordered
/// one with the same bounds cover the same pixels.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct Quad {
    pub bounds: Bounds,
    pub corners: Corners,
    pub border_width: f32,
    /// 1.0 when `side_border` colours the left and right edges; 0.0 when
    /// `border` colours all four.
    has_side_border: f32,
    _pad: [f32; 2],
    pub background: Fill,
    /// The border's colour — on the top and bottom only, when a side border is set.
    pub border: Fill,
    /// The left and right edges' colour. Through a corner the two blend by
    /// angle. Lit window chrome needs it: a macOS rim is not the same on its
    /// sides as on its top, and the reference shows it pixel for pixel.
    pub side_border: Rgba,
    /// The glass rim, if any: see [`Specular`].
    pub specular: Specular,
}

/// Light catching a glass edge, after aave's liquid glass: a thin rim that is
/// brightest where the edge faces the light (from both sides, so opposite
/// corners), plus a softer glow lobe at those corners. Zero strengths draw
/// nothing. A negative strength darkens instead of lighting, which is how the
/// rim reads on a light surface.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct Specular {
    /// The rim: how bright, and how many points in from the edge it reaches.
    pub edge: f32,
    pub edge_width: f32,
    /// The corner glow, and how far in its band reaches, in points.
    pub glow: f32,
    pub glow_depth: f32,
    /// Where the light comes from, in radians from +x, clockwise (y is down).
    pub angle: f32,
    /// How tightly the glow hugs the lit corners: 0–1, smaller is tighter.
    pub spread: f32,
    _pad: [f32; 2],
}

impl Specular {
    pub const fn new(
        edge: f32,
        edge_width: f32,
        glow: f32,
        glow_depth: f32,
        angle: f32,
        spread: f32,
    ) -> Self {
        Self {
            edge,
            edge_width,
            glow,
            glow_depth,
            angle,
            spread,
            _pad: [0.0; 2],
        }
    }
}

impl Quad {
    pub fn new(bounds: Bounds, corners: Corners, background: Fill) -> Self {
        Self {
            bounds,
            corners,
            background,
            ..Self::default()
        }
    }

    pub fn bordered(self, width: f32, border: Fill) -> Self {
        Self {
            border_width: width,
            border,
            ..self
        }
    }

    /// A glass rim: see [`Specular`].
    pub fn glass(self, specular: Specular) -> Self {
        Self { specular, ..self }
    }

    /// Colour the left and right edges apart from the top and bottom.
    pub fn with_side_border(self, sides: Rgba) -> Self {
        Self {
            side_border: sides,
            has_side_border: 1.0,
            ..self
        }
    }
}

/// A drop shadow: `bounds` blurred by a Gaussian of standard deviation `sigma`.
///
/// `bounds` is where the shadow's shape sits, so an offset shadow is written
/// as the caster's bounds moved, not as a separate field.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct Shadow {
    pub bounds: Bounds,
    pub corners: Corners,
    pub color: Rgba,
    pub sigma: f32,
    /// 1.0 for an inner shadow: see [`Shadow::inset`].
    inset: f32,
    /// An inner shadow's hole, relative to `bounds`: moved by `offset`, then
    /// shrunk by `spread` on every side.
    pub offset: [f32; 2],
    pub spread: f32,
    _pad: [f32; 3],
}

impl Shadow {
    pub fn new(bounds: Bounds, corners: Corners, sigma: f32, color: Rgba) -> Self {
        Self {
            bounds,
            corners,
            color,
            sigma,
            ..Self::default()
        }
    }

    /// CSS's `box-shadow: inset`: paint inside the shape `bounds`, everywhere
    /// except a blurred copy of it moved by `offset` and shrunk by `spread`.
    /// A one-point `offset` down with no blur is the lit top edge of a glass
    /// plate; a `spread` of one with no offset is an inner ring.
    pub fn inset(
        bounds: Bounds,
        corners: Corners,
        sigma: f32,
        offset: [f32; 2],
        spread: f32,
        color: Rgba,
    ) -> Self {
        Self {
            bounds,
            corners,
            color,
            sigma,
            inset: 1.0,
            offset,
            spread,
            _pad: [0.0; 3],
        }
    }

    pub fn is_inset(&self) -> bool {
        self.inset != 0.0
    }
}

/// Fade what is drawn toward the edges of `bounds`: to nothing at the edge,
/// to full `bands[i]` points inside it — top, right, bottom, left; zero for no
/// fade on that side. Unlike painting a gradient over content, this fades the
/// content itself, so it works over glass or an unknown backdrop.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Fade {
    pub bounds: Bounds,
    pub bands: [f32; 4],
}

/// A glyph or other coverage mask: `tile` in the mask atlas, tinted `color`,
/// drawn one texel to one pixel. `bounds` must land on whole pixels at the
/// painter's scale, which [`crate::Text::paint`] guarantees.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct GlyphSprite {
    pub bounds: Bounds,
    pub color: Rgba,
    pub tile: [u32; 4],
}

impl GlyphSprite {
    pub fn new(bounds: Bounds, color: Rgba, tile: [u32; 4]) -> Self {
        Self {
            bounds,
            color,
            tile,
        }
    }
}

/// An RGBA image from the image atlas, stretched over `bounds` with bilinear
/// filtering and clipped to `corners`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct ImageSprite {
    pub bounds: Bounds,
    pub corners: Corners,
    pub tile: [u32; 4],
    pub opacity: f32,
    _pad: [f32; 3],
}

impl ImageSprite {
    pub fn new(bounds: Bounds, corners: Corners, tile: [u32; 4]) -> Self {
        Self {
            bounds,
            corners,
            tile,
            opacity: 1.0,
            _pad: [0.0; 3],
        }
    }
}

/// One thing to draw, in painter's order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Primitive {
    Quad(Quad),
    Shadow(Shadow),
    Glyph(GlyphSprite),
    Image(ImageSprite),
    /// Everything after this is clipped to the rectangle, or not clipped at
    /// all for `None`, until the next `Clip`. A scissor, so rectangular only;
    /// rounded clipping is the primitive's own `corners`.
    Clip(Option<Bounds>),
    /// Everything after this fades at the edges of a region, or not at all
    /// for `None`, until the next `Fade`. One at a time: they do not nest.
    Fade(Option<Fade>),
    /// Blur what is already drawn under a shape — frosted glass. Only
    /// [`crate::Painter::render`] draws it; inside someone else's pass
    /// ([`crate::Painter::record`]) it is skipped.
    Backdrop(Backdrop),
}

/// What lies under `bounds`, blurred by a Gaussian of standard deviation
/// `sigma` points and painted back inside the rounded rectangle. Draw a tint
/// over it to make frosted glass; on its own it is only the blur.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Backdrop {
    pub bounds: Bounds,
    pub corners: Corners,
    pub sigma: f32,
}

/// Everything in one frame, back to front.
///
/// Order is the only hierarchy. Consecutive primitives of one kind under one
/// clip become one instanced draw, so a scene is cheapest when it is written
/// in runs.
#[derive(Clone, Debug, Default)]
pub struct Scene {
    pub primitives: Vec<Primitive>,
    clips: Vec<Bounds>,
}

impl Scene {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.primitives.clear();
        self.clips.clear();
    }

    pub fn quad(&mut self, q: Quad) -> &mut Self {
        self.primitives.push(Primitive::Quad(q));
        self
    }

    pub fn shadow(&mut self, s: Shadow) -> &mut Self {
        self.primitives.push(Primitive::Shadow(s));
        self
    }

    pub fn glyph(&mut self, g: GlyphSprite) -> &mut Self {
        self.primitives.push(Primitive::Glyph(g));
        self
    }

    pub fn image(&mut self, i: ImageSprite) -> &mut Self {
        self.primitives.push(Primitive::Image(i));
        self
    }

    /// Clip what follows to `b`, intersected with any clip already pushed.
    pub fn push_clip(&mut self, b: Bounds) {
        let b = match self.clips.last() {
            Some(outer) => intersect(*outer, b),
            None => b,
        };
        self.clips.push(b);
        self.primitives.push(Primitive::Clip(Some(b)));
    }

    pub fn backdrop(&mut self, b: Backdrop) -> &mut Self {
        self.primitives.push(Primitive::Backdrop(b));
        self
    }

    /// Fade what follows at the edges of `f`, until [`Scene::pop_fade`].
    pub fn push_fade(&mut self, f: Fade) {
        self.primitives.push(Primitive::Fade(Some(f)));
    }

    pub fn pop_fade(&mut self) {
        self.primitives.push(Primitive::Fade(None));
    }

    pub fn pop_clip(&mut self) {
        self.clips.pop();
        self.primitives
            .push(Primitive::Clip(self.clips.last().copied()));
    }
}

fn intersect(a: Bounds, b: Bounds) -> Bounds {
    let x0 = a.origin[0].max(b.origin[0]);
    let y0 = a.origin[1].max(b.origin[1]);
    let x1 = (a.origin[0] + a.size[0]).min(b.origin[0] + b.size[0]);
    let y1 = (a.origin[1] + a.size[1]).min(b.origin[1] + b.size[1]);
    Bounds::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

const _: () = {
    assert!(size_of::<Bounds>() == 16);
    assert!(size_of::<Corners>() == 32);
    assert!(size_of::<Fill>() == 48);
    assert!(size_of::<Quad>() == 208);
    assert!(size_of::<Shadow>() == 96);
    assert!(size_of::<GlyphSprite>() == 48);
    assert!(size_of::<ImageSprite>() == 80);
};
