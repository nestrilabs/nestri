//! Image effects for artwork: scanlines, Bayer dither, halftone, ASCII.
//!
//! Ported from Zeron's `new_thread_background_effects.rs` (MIT, Copyright (c)
//! 2026 Wing), numbers unchanged. They run on the CPU, once per picture, on
//! straight-alpha RGBA — the result is an ordinary image, so it draws on any
//! backend and costs nothing per frame. Make the picture at the pixel size it
//! will be drawn at: the patterns are in pixels, and scaling them smears them.

/// Which treatment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Effect {
    /// Every third row at 52%: darkened on a dark theme, lifted toward white
    /// on a light one.
    Scanlines,
    /// A 4×4 Bayer matrix on 2×2-pixel dots: each dot is its colour at full
    /// brightness or nearly black. The same on either theme.
    Dither,
    /// 4-pixel cells, each a dot whose radius follows the cell's brightness,
    /// laid 40% over the picture.
    Halftone,
    /// 5×7 bitmap glyphs in 6×8 cells, denser where the picture is brighter,
    /// laid 40% over the picture.
    Ascii,
}

impl Effect {
    pub const ALL: [Effect; 4] = [
        Effect::Scanlines,
        Effect::Dither,
        Effect::Halftone,
        Effect::Ascii,
    ];

    /// `"scanlines"`, `"dither"`, `"halftone"`, `"ascii"`.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "scanlines" => Effect::Scanlines,
            "dither" => Effect::Dither,
            "halftone" => Effect::Halftone,
            "ascii" => Effect::Ascii,
            _ => return None,
        })
    }
}

/// `effect` over a `width`×`height` straight-alpha RGBA picture. `light` is
/// the theme the result sits in: ink on paper rather than light on dark.
pub fn apply(effect: Effect, width: u32, height: u32, rgba: &[u8], light: bool) -> Vec<u8> {
    assert_eq!(
        rgba.len(),
        (width * height * 4) as usize,
        "not a {width}×{height} RGBA picture"
    );
    let p = Picture {
        width,
        height,
        rgba,
    };
    match effect {
        Effect::Scanlines => p.scanlines(light),
        Effect::Dither => p.dither(),
        Effect::Halftone => p.halftone(light),
        Effect::Ascii => p.ascii(light),
    }
}

struct Picture<'a> {
    width: u32,
    height: u32,
    rgba: &'a [u8],
}

impl Picture<'_> {
    fn at(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        [
            self.rgba[i],
            self.rgba[i + 1],
            self.rgba[i + 2],
            self.rgba[i + 3],
        ]
    }

    /// Rec. 709 luma, as the `image` crate's `to_luma8` that Zeron samples.
    fn luma(&self, x: u32, y: u32) -> u8 {
        let [r, g, b, _] = self.at(x, y);
        (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32)
            .round()
            .min(255.0) as u8
    }

    fn map(&self, f: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.rgba.len());
        for y in 0..self.height {
            for x in 0..self.width {
                out.extend_from_slice(&f(x, y));
            }
        }
        out
    }

    fn scanlines(&self, light: bool) -> Vec<u8> {
        self.map(|x, y| {
            let [r, g, b, a] = self.at(x, y);
            let gain = if y % 3 == 0 { 0.52 } else { 1.0 };
            let c = |v: u8| {
                if light {
                    (v as f32 + (255.0 - v as f32) * (1.0 - gain)) as u8
                } else {
                    (v as f32 * gain) as u8
                }
            };
            [c(r), c(g), c(b), a]
        })
    }

    fn dither(&self) -> Vec<u8> {
        const BAYER: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
        self.map(|x, y| {
            // One decision per 2×2 dot, sampled at its centre.
            let (dx, dy) = (x / 2 * 2, y / 2 * 2);
            let src = self.at((dx + 1).min(self.width - 1), (dy + 1).min(self.height - 1));
            dither_color(src, BAYER[(dy / 2 % 4) as usize][(dx / 2 % 4) as usize])
        })
    }

    fn halftone(&self, light: bool) -> Vec<u8> {
        let paper: f32 = if light { 255.0 } else { 0.0 };
        self.map(|x, y| {
            let (cx, cy) = (x / 4 * 4, y / 4 * 4);
            let luma = self.luma(cx.min(self.width - 1), cy.min(self.height - 1));
            let luma = if light { 255 - luma } else { luma };
            let radius = 2.0 * (0.3 + 0.7 * (luma as f32 / 255.0).sqrt());
            let [dr, dg, db, da] =
                self.at((cx + 2).min(self.width - 1), (cy + 2).min(self.height - 1));
            let d = (((x - cx) as f32 - 1.5).powi(2) + ((y - cy) as f32 - 1.5).powi(2)).sqrt();
            let coverage = (radius + 0.5 - d).clamp(0.0, 1.0) * da as f32 / 255.0;
            let [r, g, b, a] = self.at(x, y);
            let blend = |s: u8, dot: u8| {
                (s as f32 * 0.60 + (dot as f32 * coverage + paper * (1.0 - coverage)) * 0.40) as u8
            };
            [blend(r, dr), blend(g, dg), blend(b, db), a]
        })
    }

    fn ascii(&self, light: bool) -> Vec<u8> {
        // Ten densities, sparse to dense, five columns wide.
        const GLYPHS: [[u8; 7]; 10] = [
            [0, 0, 0, 0, 0, 0, 0],
            [0, 0, 0, 0, 0, 4, 0],
            [0, 4, 0, 0, 4, 0, 0],
            [0, 0, 0, 14, 0, 0, 0],
            [0, 0, 14, 0, 14, 0, 0],
            [0, 4, 4, 31, 4, 4, 0],
            [0, 21, 14, 31, 14, 21, 0],
            [10, 10, 31, 10, 31, 10, 10],
            [17, 2, 4, 4, 8, 16, 17],
            [14, 17, 23, 21, 23, 16, 14],
        ];
        let paper: f32 = if light { 255.0 } else { 0.0 };
        self.map(|x, y| {
            let sx = (x / 6 * 6 + 3).min(self.width - 1);
            let sy = (y / 8 * 8 + 4).min(self.height - 1);
            let l = self.luma(sx, sy);
            let density = if light { 255 - l } else { l };
            let index = ((density as f32 / 255.0).sqrt() * 9.0) as usize;
            let ink =
                x % 6 < 5 && y % 8 < 7 && GLYPHS[index][(y % 8) as usize] & (1 << (4 - x % 6)) != 0;
            let [r, g, b, a] = self.at(x, y);
            let [cr, cg, cb, _] = self.at(sx, sy);
            let mix = |base: u8, glyph: u8| {
                (base as f32 * 0.60 + if ink { glyph as f32 } else { paper } * 0.40) as u8
            };
            [mix(r, cr), mix(g, cg), mix(b, cb), a]
        })
    }
}

fn dither_color([r, g, b, a]: [u8; 4], threshold: u8) -> [u8; 4] {
    let peak = r.max(g).max(b) as f32;
    let bright = peak / 255.0 > (threshold as f32 + 0.5) / 16.0;
    let gain = if bright { 255.0 / peak.max(1.0) } else { 0.08 };
    [
        (r as f32 * gain).round() as u8,
        (g as f32 * gain).round() as u8,
        (b as f32 * gain).round() as u8,
        a,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(w: u32, h: u32, c: [u8; 4]) -> Vec<u8> {
        c.repeat((w * h) as usize)
    }

    #[test]
    fn every_effect_keeps_size_and_alpha() {
        let src = flat(13, 9, [200, 120, 40, 77]);
        for e in Effect::ALL {
            for light in [false, true] {
                let out = apply(e, 13, 9, &src, light);
                assert_eq!(out.len(), src.len(), "{e:?}");
                assert!(out.chunks(4).all(|p| p[3] == 77), "{e:?} changed alpha");
            }
        }
    }

    #[test]
    fn scanlines_darken_every_third_row() {
        let out = apply(
            Effect::Scanlines,
            2,
            4,
            &flat(2, 4, [200, 200, 200, 255]),
            false,
        );
        let row = |y: usize| out[y * 8];
        assert_eq!((row(0), row(1), row(2), row(3)), (104, 200, 200, 104));
        let lit = apply(
            Effect::Scanlines,
            2,
            4,
            &flat(2, 4, [100, 100, 100, 255]),
            true,
        );
        assert!(
            lit[0] > 100 && lit[8] == 100,
            "light mode lifts, not darkens"
        );
    }

    #[test]
    fn dither_is_two_levels_in_two_by_two_dots() {
        let out = apply(Effect::Dither, 8, 8, &flat(8, 8, [128, 64, 0, 255]), false);
        for p in out.chunks(4) {
            // Full brightness, hue kept — or nearly black.
            assert!(p[..3] == [255, 128, 0] || p[..3] == [10, 5, 0], "{p:?}");
        }
        let px = |x: usize, y: usize| out[(y * 8 + x) * 4];
        for (x, y) in [(0, 0), (2, 0), (0, 2), (6, 6)] {
            assert_eq!(px(x, y), px(x + 1, y + 1), "dot at ({x}, {y}) is not 2×2");
        }
    }

    #[test]
    fn effects_parse_by_name() {
        for e in Effect::ALL {
            let name = format!("{e:?}").to_lowercase();
            assert_eq!(Effect::parse(&name), Some(e));
        }
    }
}
