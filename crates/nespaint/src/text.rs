//! Text: shaping and layout by cosmic-text, rasterisation by swash, and
//! glyph sprites into a [`Scene`].
//!
//! 0069 is explicit that this is where UI rendering difficulty actually lives
//! and that we do not handcraft it. What is ours is small: the atlas, the
//! sprite, and the contrast and gamma correction in `sprite.slang`, ported
//! from gpui, which is the difference between text that looks shipped and text
//! that looks homemade.
//!
//! Layout happens in **pixels** — the font size times the scale — so hinting
//! and subpixel positioning are decided at the resolution the glyph is drawn
//! at. Positions go back into the scene in points, and the painter's scale
//! turns them back into the same whole pixels.

use std::collections::HashMap;

use cosmic_text::{
    Attrs, Buffer, CacheKey, Ellipsize, EllipsizeHeightLimit, Family, FontSystem, Metrics, Shaping,
    SwashCache, SwashContent, Weight, Wrap, fontdb,
};

use crate::atlas::{Atlas, Tile};
use crate::scene::{Bounds, GlyphSprite, Rgba, Scene};

/// Geist, the face nesktop is specified in. Bundled, OFL 1.1 (`fonts/OFL.txt`).
pub const GEIST: &[&[u8]] = &[
    include_bytes!("../fonts/Geist-Regular.ttf"),
    include_bytes!("../fonts/Geist-Medium.ttf"),
    include_bytes!("../fonts/Geist-SemiBold.ttf"),
];

#[derive(Clone, Debug, PartialEq)]
pub struct TextStyle {
    /// A family name as the font file declares it: `"Geist"`.
    pub family: String,
    /// 100–900; 400 is regular, 600 semibold.
    pub weight: u16,
    /// Points.
    pub size: f32,
    /// Points, baseline to baseline.
    pub line_height: f32,
    /// Cut to one line with an ellipsis when it would overflow the width.
    pub single_line: bool,
}

impl TextStyle {
    pub fn new(family: &str, weight: u16, size: f32) -> Self {
        Self {
            family: family.into(),
            weight,
            size,
            line_height: (size * 1.25).round(),
            single_line: true,
        }
    }
}

/// Shaped, laid-out text, ready to paint anywhere.
pub struct TextLayout {
    buffer: Buffer,
    scale: f32,
    /// Points.
    pub width: f32,
    /// Points: line height times lines.
    pub height: f32,
    /// Points from the layout's top to the first baseline.
    pub baseline: f32,
}

impl TextLayout {
    /// Where each glyph sits, as `(byte range in the source text, x, width)`
    /// in points from the layout's left edge. What an underline under matched
    /// characters, or a caret, is placed from.
    pub fn glyph_spans(&self) -> Vec<(std::ops::Range<usize>, f32, f32)> {
        let s = self.scale;
        self.buffer
            .layout_runs()
            .flat_map(|run| {
                run.glyphs
                    .iter()
                    .map(move |g| (g.start..g.end, g.x / s, g.w / s))
            })
            .collect()
    }
}

pub struct Text {
    fonts: FontSystem,
    swash: SwashCache,
    /// `None` for a glyph with no pixels — a space — so it is not rasterised twice.
    glyphs: HashMap<CacheKey, Option<(Tile, [i32; 2])>>,
    /// Coverage, one byte per texel. The painter uploads it.
    pub atlas: Atlas,
}

impl Text {
    /// A text system over exactly these font files, and nothing from the host.
    pub fn new<'a>(fonts: impl IntoIterator<Item = &'a [u8]>) -> Self {
        let mut db = fontdb::Database::new();
        for f in fonts {
            db.load_font_data(f.to_vec());
        }
        let fonts = FontSystem::new_with_locale_and_db("en-US".into(), db);
        Self {
            fonts,
            swash: SwashCache::new(),
            glyphs: HashMap::new(),
            atlas: Atlas::new(1024, 1),
        }
    }

    /// The bundled Geist faces.
    pub fn geist() -> Self {
        Self::new(GEIST.iter().copied())
    }

    /// Shape `text` in `style` at `scale` pixels per point, wrapping — or
    /// ellipsising, for a single-line style — at `max_width` points.
    pub fn layout(
        &mut self,
        text: &str,
        style: &TextStyle,
        max_width: Option<f32>,
        scale: f32,
    ) -> TextLayout {
        let metrics = Metrics::new(style.size * scale, style.line_height * scale);
        let mut buffer = Buffer::new(&mut self.fonts, metrics);
        {
            let mut b = buffer.borrow_with(&mut self.fonts);
            b.set_size(max_width.map(|w| w * scale), None);
            if style.single_line {
                b.set_wrap(Wrap::None);
                if max_width.is_some() {
                    b.set_ellipsize(Ellipsize::End(EllipsizeHeightLimit::Lines(1)));
                }
            } else {
                b.set_wrap(Wrap::WordOrGlyph);
            }
            let attrs = Attrs::new()
                .family(Family::Name(&style.family))
                .weight(Weight(style.weight));
            b.set_text(text, &attrs, Shaping::Advanced, None);
            b.shape_until_scroll(false);
        }
        let mut width: f32 = 0.0;
        let mut lines = 0;
        let mut baseline = None;
        for run in buffer.layout_runs() {
            width = width.max(run.line_w);
            lines += 1;
            baseline.get_or_insert(run.line_y);
        }
        TextLayout {
            buffer,
            scale,
            width: width / scale,
            height: lines as f32 * style.line_height,
            baseline: baseline.unwrap_or(0.0) / scale,
        }
    }

    /// Emit `layout`'s glyphs into `scene` with the layout's top-left at
    /// `origin` (points). The origin is snapped to the pixel grid vertically,
    /// where the hinting was done; horizontally, swash's subpixel bins take
    /// the fraction.
    pub fn paint(&mut self, scene: &mut Scene, layout: &TextLayout, origin: [f32; 2], color: Rgba) {
        let s = layout.scale;
        let ox = origin[0] * s;
        let oy = (origin[1] * s).round();
        for run in layout.buffer.layout_runs() {
            for glyph in run.glyphs {
                let physical = glyph.physical((ox, oy + run.line_y), 1.0);
                let Some((tile, [left, top])) = self.glyph(physical.cache_key) else {
                    continue;
                };
                let x = (physical.x + left) as f32;
                let y = (physical.y - top) as f32;
                scene.glyph(GlyphSprite::new(
                    Bounds::new(x / s, y / s, tile[2] as f32 / s, tile[3] as f32 / s),
                    color,
                    tile,
                ));
            }
        }
    }

    fn glyph(&mut self, key: CacheKey) -> Option<(Tile, [i32; 2])> {
        if let Some(hit) = self.glyphs.get(&key) {
            return *hit;
        }
        let entry = self
            .swash
            .get_image_uncached(&mut self.fonts, key)
            .and_then(|image| {
                let (w, h) = (image.placement.width, image.placement.height);
                if w == 0 || h == 0 {
                    return None;
                }
                let mask = match image.content {
                    SwashContent::Mask => image.data,
                    // Neither is asked for — swash renders a coverage mask unless
                    // told otherwise — and colour glyphs (emoji) are not supported
                    // yet. Dropped rather than drawn wrong.
                    SwashContent::SubpixelMask | SwashContent::Color => return None,
                };
                let tile = self.atlas.allocate(w, h)?;
                self.atlas.write(tile, &mask);
                Some((tile, [image.placement.left, image.placement.top]))
            });
        self.glyphs.insert(key, entry);
        entry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geist_loads_and_shapes() {
        let mut t = Text::geist();
        let style = TextStyle::new("Geist", 600, 14.0);
        let l = t.layout("Amazon BR", &style, None, 2.0);
        assert!(l.width > 50.0 && l.width < 100.0, "width {}", l.width);
        let mut scene = Scene::new();
        t.paint(&mut scene, &l, [0.0, 0.0], Rgba::grey8(255));
        // Nine characters, one space: eight glyphs with pixels.
        assert_eq!(scene.primitives.len(), 8);
    }

    #[test]
    fn glyph_spans_cover_the_text_left_to_right() {
        let mut t = Text::geist();
        let l = t.layout("Hollow", &TextStyle::new("Geist", 500, 14.0), None, 1.5);
        let spans = l.glyph_spans();
        assert_eq!(spans.len(), 6);
        assert_eq!(spans[0].0, 0..1);
        assert!(spans.windows(2).all(|w| w[1].1 > w[0].1));
        let last = spans.last().unwrap();
        assert!((last.1 + last.2 - l.width).abs() < 0.5);
    }

    #[test]
    fn a_single_line_style_ellipsises_at_the_width() {
        let mut t = Text::geist();
        let style = TextStyle::new("Geist", 400, 14.0);
        let full = t.layout("Hollow Knight: Silksong", &style, None, 2.0);
        let cut = t.layout("Hollow Knight: Silksong", &style, Some(80.0), 2.0);
        assert!(cut.width <= 80.0 + 0.5, "cut to {}", cut.width);
        assert!(cut.width < full.width);
    }
}
