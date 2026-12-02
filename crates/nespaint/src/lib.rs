//! The scene and renderer the client's surfaces draw with.
//!
//! 0069: the render path is ours, written against `ash` inside the Vulkan
//! context that already owns the frame, because the decoder and the renderer
//! must share a device and no toolkit lets them. This crate is that path. It is
//! a scene and a renderer, and it is not called an engine.
//!
//! - [`scene`] is plain data — the portable layer.
//! - [`Painter`] records a scene into a render pass the caller owns.
//! - [`Headless`] owns a device with no window, for tests and fixtures.
//! - [`Text`] shapes and rasterises into a mask atlas; [`Images`] packs RGBA.
//!
//! It depends on nothing but `ash` and cosmic-text, so `nesvideo` can hand it `nesrecon`'s
//! device and `nesktop` can use it without the reconstruction SDK.

pub mod atlas;
mod backdrop;
pub mod effects;
pub mod headless;
pub mod images;
pub mod painter;
pub mod scene;
pub mod text;

pub use backdrop::Target;
pub use effects::Effect;
pub use headless::{Frame, Headless};
pub use images::{Image, Images};
pub use painter::{Gpu, Painter};
pub use scene::{
    Backdrop, Bounds, Corners, Fade, Fill, GlyphSprite, ImageSprite, Primitive, Quad, Rgba, Scene,
    Shadow, Specular,
};
pub use text::{Text, TextLayout, TextStyle};
