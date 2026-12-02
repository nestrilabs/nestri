//! A CPU-side texture atlas: a shelf packer over one byte buffer.
//!
//! The painter uploads this buffer whole into a host-visible **storage
//! buffer**, and the sprite shaders read it by index. It is not a `VkImage`:
//! an image would need a layout transition and a copy on a queue the painter
//! does not own, and 0069 exists so the painter asks its host for a device and
//! nothing else. Glyphs are drawn one texel to one pixel, so the sampler an
//! image would have bought is not needed; images do their own bilinear.

/// Where something lives in an atlas, in texels: `[x, y, width, height]`.
pub type Tile = [u32; 4];

struct Shelf {
    y: u32,
    height: u32,
    /// The next free column.
    x: u32,
}

pub struct Atlas {
    width: u32,
    height: u32,
    max_height: u32,
    bytes_per_texel: u32,
    data: Vec<u8>,
    shelves: Vec<Shelf>,
    /// Bumped on every write, so the painter re-uploads only when it moved.
    generation: u64,
}

/// Empty texels between neighbours, so a bilinear read at a tile's edge
/// cannot reach into the next one.
const GUTTER: u32 = 1;

impl Atlas {
    /// `bytes_per_texel` is 1 for a coverage mask, 4 for premultiplied RGBA.
    pub fn new(width: u32, bytes_per_texel: u32) -> Self {
        let height = 256;
        Self {
            width,
            height,
            max_height: 8192,
            bytes_per_texel,
            data: vec![0; (width * height * bytes_per_texel) as usize],
            shelves: Vec::new(),
            generation: 1,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Reserve a `w`×`h` tile, growing downward when the shelves are full.
    /// `None` only when the atlas is at its maximum height and still full.
    pub fn allocate(&mut self, w: u32, h: u32) -> Option<Tile> {
        let (gw, gh) = (w + GUTTER, h + GUTTER);
        if gw > self.width {
            return None;
        }
        // The best shelf is the shortest that fits, so a 9 px glyph does not
        // take a row a 40 px one opened.
        let best = self
            .shelves
            .iter_mut()
            .filter(|s| s.height >= gh && self.width - s.x >= gw)
            .min_by_key(|s| s.height);
        if let Some(shelf) = best {
            let tile = [shelf.x, shelf.y, w, h];
            shelf.x += gw;
            return Some(tile);
        }
        let y = self.shelves.last().map_or(0, |s| s.y + s.height);
        while y + gh > self.height {
            if self.height >= self.max_height {
                return None;
            }
            self.height = (self.height * 2).min(self.max_height);
            self.data.resize(
                (self.width * self.height * self.bytes_per_texel) as usize,
                0,
            );
            self.generation += 1;
        }
        self.shelves.push(Shelf {
            y,
            height: gh,
            x: gw,
        });
        Some([0, y, w, h])
    }

    /// Copy tightly packed texels into `tile`.
    pub fn write(&mut self, tile: Tile, texels: &[u8]) {
        let [x, y, w, h] = tile;
        let bpt = self.bytes_per_texel as usize;
        assert_eq!(texels.len(), w as usize * h as usize * bpt);
        let row = w as usize * bpt;
        for r in 0..h as usize {
            let dst = ((y as usize + r) * self.width as usize + x as usize) * bpt;
            self.data[dst..dst + row].copy_from_slice(&texels[r * row..(r + 1) * row]);
        }
        self.generation += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_never_overlap_and_the_atlas_grows() {
        let mut a = Atlas::new(64, 1);
        let mut tiles = Vec::new();
        for i in 0..200u32 {
            let t = a.allocate(3 + i % 11, 2 + i % 17).expect("room");
            tiles.push(t);
        }
        assert!(
            a.height() > 256,
            "should have grown past the first 256 rows"
        );
        for (i, p) in tiles.iter().enumerate() {
            assert!(p[0] + p[2] <= a.width() && p[1] + p[3] <= a.height());
            for q in &tiles[i + 1..] {
                let apart = p[0] + p[2] + GUTTER <= q[0]
                    || q[0] + q[2] + GUTTER <= p[0]
                    || p[1] + p[3] + GUTTER <= q[1]
                    || q[1] + q[3] + GUTTER <= p[1];
                assert!(apart, "{p:?} and {q:?} touch");
            }
        }
    }

    #[test]
    fn a_tile_wider_than_the_atlas_is_refused() {
        assert_eq!(Atlas::new(16, 1).allocate(16, 1), None);
    }
}
