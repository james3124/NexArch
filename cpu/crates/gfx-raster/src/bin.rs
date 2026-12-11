//! Two-pass tile binner.
//!
//! [`Binner::bin`] first counts how many tile references every triangle
//! produces, then scatters the triangle indices into one flat `u32` array.
//! Each tile's slice is finally counting-sorted by `depth_key` ascending so
//! that the rasterizer visits geometry front-to-back (which is what makes the
//! early-Z test pay off).

use gfx_core::Rect;

use crate::TriRec;
use crate::raster::triangle_screen_bounds;

/// One tile's slice of the shared reference array.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TileBin {
    /// Offset into [`Binner::refs`].
    pub offset: u32,
    /// Number of references in this tile.
    pub count: u32,
}

/// Summary produced by [`Binner::bin`].
#[derive(Clone, Copy, Debug, Default)]
pub struct BinStats {
    /// Triangles that produced at least one tile reference.
    pub tris: u32,
    /// Total tile references written.
    pub refs: u32,
    /// Tiles with a non-empty bin.
    pub tiles_touched: u32,
}

/// Screen-space triangle binner.
pub struct Binner {
    width: u32,
    height: u32,
    tile: u32,
    tiles_x: u32,
    tiles_y: u32,
    bins: Vec<TileBin>,
    refs: Vec<u32>,
    /// Per-triangle screen bounds from the count pass, reused by the scatter
    /// pass so `triangle_screen_bounds` is only evaluated once per triangle.
    bounds: Vec<Rect>,
    /// Scratch space for the per-tile counting sort (max bin length).
    scratch: Vec<u32>,
    /// Per-tile cursors during scatter, and per-tile counts during counting.
    cursors: Vec<u32>,
}

impl Binner {
    /// Create a binner for a `width * height` framebuffer split into `tile`
    /// pixel tiles. `tile` is clamped to at least 1.
    #[must_use]
    pub fn new(width: u32, height: u32, tile: u32) -> Self {
        let tile = tile.max(1);
        let tiles_x = width.div_ceil(tile);
        let tiles_y = height.div_ceil(tile);
        let n = (tiles_x as usize) * (tiles_y as usize);
        Self {
            width,
            height,
            tile,
            tiles_x,
            tiles_y,
            bins: vec![TileBin::default(); n],
            refs: Vec::new(),
            bounds: Vec::new(),
            scratch: Vec::new(),
            cursors: vec![0; n],
        }
    }

    /// Reset all bins and references while keeping the allocated capacity.
    pub fn clear(&mut self) {
        self.bins.fill(TileBin::default());
        self.refs.clear();
    }

    /// Pre-grow the internal buffers so that a frame with `max_tris`
    /// triangles does not allocate.
    ///
    /// `refs` gets `max_tris` slots of headroom up front; a triangle that
    /// covers many tiles can still make the flat reference array grow on the
    /// first frame it is seen, after which the capacity is retained. In steady
    /// state `bin` performs no allocation.
    pub fn reserve(&mut self, max_tris: usize) {
        if self.refs.capacity() < max_tris {
            self.refs.reserve(max_tris - self.refs.len());
        }
        if self.bounds.capacity() < max_tris {
            self.bounds.reserve(max_tris - self.bounds.len());
        }
        if self.scratch.capacity() < max_tris {
            self.scratch.reserve(max_tris - self.scratch.len());
        }
    }

    /// Bin `tris` front-to-back per tile.
    ///
    /// Back-facing and fully off-screen triangles are dropped (they produce no
    /// references). Tile ranges are clipped to the tile grid, so a triangle
    /// crossing the framebuffer edge never writes a bin outside the grid.
    pub fn bin(&mut self, tris: &[TriRec]) -> BinStats {
        let tiles = self.bins.len();
        if tiles == 0 || tris.is_empty() {
            self.bins.fill(TileBin::default());
            self.refs.clear();
            return BinStats::default();
        }

        self.bins.fill(TileBin::default());
        self.cursors.fill(0);
        self.refs.clear();
        if self.bounds.len() < tris.len() {
            self.bounds.resize(tris.len(), Rect::EMPTY);
        }

        // Pass 1: count references per tile.
        let mut accepted = 0u32;
        let mut total = 0u32;
        for (i, tri) in tris.iter().enumerate() {
            let bounds = triangle_screen_bounds(tri, self.width, self.height);
            self.bounds[i] = bounds.unwrap_or(Rect::EMPTY);
            let Some(rect) = bounds else { continue };
            accepted += 1;
            let Some((tx0, tx1, ty0, ty1)) = self.tile_range(rect) else {
                continue;
            };
            for ty in ty0..=ty1 {
                let row = ty as usize * self.tiles_x as usize;
                for tx in tx0..=tx1 {
                    self.cursors[row + tx as usize] += 1;
                    total += 1;
                }
            }
        }

        // Prefix sum into the bin table.
        let mut running = 0u32;
        let mut touched = 0u32;
        for i in 0..tiles {
            let count = self.cursors[i];
            self.bins[i] = TileBin {
                offset: running,
                count,
            };
            if count != 0 {
                touched += 1;
            }
            running += count;
        }

        self.refs.resize(total as usize, 0);

        // Scatter cursors start at each tile's offset.
        for i in 0..tiles {
            self.cursors[i] = self.bins[i].offset;
        }

        // Pass 2: scatter triangle indices.
        for (i, _tri) in tris.iter().enumerate() {
            let rect = self.bounds[i];
            if rect.is_empty() {
                continue;
            }
            let Some((tx0, tx1, ty0, ty1)) = self.tile_range(rect) else {
                continue;
            };
            for ty in ty0..=ty1 {
                let row = ty as usize * self.tiles_x as usize;
                for tx in tx0..=tx1 {
                    let slot = &mut self.cursors[row + tx as usize];
                    let at = *slot as usize;
                    if let Some(dst) = self.refs.get_mut(at) {
                        *dst = i as u32;
                    }
                    *slot += 1;
                }
            }
        }

        // Per-tile counting sort by depth_key (ascending, 0 = nearest).
        self.sort_by_depth(tris);

        BinStats {
            tris: accepted,
            refs: total,
            tiles_touched: touched,
        }
    }

    /// Tile bins, indexed by [`crate::tile_index`].
    #[must_use]
    pub fn bins(&self) -> &[TileBin] {
        &self.bins
    }

    /// Flat array of triangle indices, sliced per tile by [`TileBin`].
    #[must_use]
    pub fn refs(&self) -> &[u32] {
        &self.refs
    }

    #[must_use]
    pub const fn tiles_x(&self) -> u32 {
        self.tiles_x
    }

    #[must_use]
    pub const fn tiles_y(&self) -> u32 {
        self.tiles_y
    }

    #[must_use]
    pub const fn tile_size(&self) -> u32 {
        self.tile
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Tile range covered by a (screen-clipped) pixel rect.
    fn tile_range(&self, rect: Rect) -> Option<(u32, u32, u32, u32)> {
        if rect.is_empty() || self.tiles_x == 0 || self.tiles_y == 0 {
            return None;
        }
        let tile = self.tile as i32;
        let tx0 = (rect.x / tile).max(0);
        let tx1 = ((rect.right() - 1) / tile).min(self.tiles_x as i32 - 1);
        let ty0 = (rect.y / tile).max(0);
        let ty1 = ((rect.bottom() - 1) / tile).min(self.tiles_y as i32 - 1);
        if tx0 > tx1 || ty0 > ty1 {
            return None;
        }
        Some((tx0 as u32, tx1 as u32, ty0 as u32, ty1 as u32))
    }

    fn sort_by_depth(&mut self, tris: &[TriRec]) {
        let mut max_count = 0usize;
        for b in &self.bins {
            max_count = max_count.max(b.count as usize);
        }
        if max_count > self.scratch.len() {
            self.scratch.resize(max_count, 0);
        }

        for b in &self.bins {
            let n = b.count as usize;
            if n <= 1 {
                continue;
            }
            let base = b.offset as usize;
            if base + n > self.refs.len() {
                continue;
            }

            let mut buckets = [0u32; 256];
            for i in 0..n {
                let tri = self.refs[base + i] as usize;
                let key = tris.get(tri).map_or(0, |t| t.depth_key as usize);
                buckets[key] += 1;
            }
            let mut sum = 0u32;
            for slot in &mut buckets {
                let c = *slot;
                *slot = sum;
                sum += c;
            }
            for i in 0..n {
                let tri = self.refs[base + i];
                let key = tris.get(tri as usize).map_or(0, |t| t.depth_key as usize);
                let at = buckets[key] as usize;
                if let Some(dst) = self.scratch.get_mut(at) {
                    *dst = tri;
                }
                buckets[key] += 1;
            }
            self.refs[base..base + n].copy_from_slice(&self.scratch[..n]);
        }
    }
}

impl core::fmt::Debug for Binner {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Binner")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("tile", &self.tile)
            .field("tiles_x", &self.tiles_x)
            .field("tiles_y", &self.tiles_y)
            .field("refs", &self.refs.len())
            .finish()
    }
}
