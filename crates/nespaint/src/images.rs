//! RGBA images — game icons, thumbnails — packed into one atlas the painter
//! uploads next to the glyph atlas.

use crate::atlas::{Atlas, Tile};

pub struct Images {
    /// Premultiplied RGBA, four bytes per texel. The painter uploads it.
    pub atlas: Atlas,
}

/// A handle to an image in the atlas. Cheap to copy; valid for the life of the
/// [`Images`] that made it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Image {
    pub tile: Tile,
}

impl Images {
    pub fn new() -> Self {
        Self {
            atlas: Atlas::new(2048, 4),
        }
    }

    /// Add a straight-alpha RGBA image, `width * height * 4` bytes. `None`
    /// when the atlas is full; a caller shows its fallback, as it would for an
    /// image that failed to load.
    pub fn insert(&mut self, width: u32, height: u32, rgba: &[u8]) -> Option<Image> {
        assert_eq!(rgba.len(), (width * height * 4) as usize);
        let tile = self.atlas.allocate(width, height)?;
        let mut premul = rgba.to_vec();
        for px in premul.chunks_exact_mut(4) {
            let a = px[3] as u32;
            for c in &mut px[..3] {
                *c = ((*c as u32 * a + 127) / 255) as u8;
            }
        }
        self.atlas.write(tile, &premul);
        Some(Image { tile })
    }
}

impl Default for Images {
    fn default() -> Self {
        Self::new()
    }
}
