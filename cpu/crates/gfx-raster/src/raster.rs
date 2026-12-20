//! Tile rasterizer: 16.8 fixed-point edge functions, early-Z, and
//! perspective-correct attribute recovery.
//!
//! Coverage is decided exactly with `i64` edge functions evaluated at pixel
//! centres (`x + 0.5`). `z`, `u/w` and `v/w` are interpolated with screen-space
//! plane equations; `u` and `v` are recovered as `(u/w) / (1/w)`.

use gfx_core::{Rect, Rgba8};

use crate::{NO_TEXTURE, TILE, TILE_AREA, TriRec, Vtx};

/// A shaded fragment handed to a [`Shade`] implementation.
#[derive(Clone, Copy, Debug)]
pub struct Fragment {
    /// Pixel x in framebuffer space.
    pub x: i32,
    /// Pixel y in framebuffer space.
    pub y: i32,
    /// Depth (`1/w`); larger is nearer.
    pub z: f32,
    /// Perspective-correct texture `u`.
    pub u: f32,
    /// Perspective-correct texture `v`.
    pub v: f32,
    /// Interpolated `1/w`.
    pub inv_w: f32,
    /// Barycentric weights for `v[0]`, `v[1]`, `v[2]`.
    pub bary: [f32; 3],
}

/// Material microkernel. The variant is selected once per triangle by the
/// caller; the rasterizer only sees this generic trait (no per-pixel dynamic
/// dispatch).
pub trait Shade {
    fn shade(&self, tri: &TriRec, frag: &Fragment) -> Rgba8;

    /// Fragment evaluation with discard support. The default forwards to
    /// [`Shade::shade`]; the DXBC pixel-shader path overrides it and
    /// returns `None` for discarded fragments — the rasterizer then skips
    /// the colour write and depth update entirely.
    fn shade_fragment(&self, tri: &TriRec, frag: &Fragment) -> Option<Rgba8> {
        Some(self.shade(tri, frag))
    }
}

/// Per-tile raster counters, accumulated by the caller.
#[derive(Clone, Copy, Debug, Default)]
pub struct RasterStats {
    /// Pixel centres inside a triangle's coverage.
    pub px_tested: u64,
    /// Fragments that passed the depth test and were shaded.
    pub px_shaded: u64,
    /// Shaded fragments belonging to a textured triangle.
    pub tex_fetches: u64,
    /// Triangles processed by [`rasterize_tri`].
    pub tris: u32,
    /// Tiles processed by [`rasterize_tile_bin`].
    pub tiles: u32,
}

/// One tile's destination: a window into the framebuffer plus a private depth
/// buffer.
///
/// `depth` is indexed by `y * TILE + x` in tile-local coordinates. `dirty` is
/// a tile-local rect (relative to `tile_x`/`tile_y`); the caller translates it
/// into framebuffer space.
#[repr(C)]
pub struct TileTarget {
    pub color: *mut u32,
    pub stride: usize,
    pub depth: [f32; TILE_AREA],
    pub tile_x: u32,
    pub tile_y: u32,
    pub width: u32,
    pub height: u32,
    pub z_max: f32,
    pub dirty: Rect,
}

impl TileTarget {
    /// Create a target for the tile at `(tile_x, tile_y)`.
    ///
    /// # Safety
    ///
    /// `color` must point at a framebuffer with `stride` pixels per row, and
    /// the rectangle `[tile_x, tile_x + width) x [tile_y, tile_y + height)`
    /// must be inside it. No other target may write the same tile
    /// concurrently.
    #[must_use]
    pub unsafe fn new(
        color: *mut u32,
        stride: usize,
        tile_x: u32,
        tile_y: u32,
        width: u32,
        height: u32,
    ) -> Self {
        Self {
            color,
            stride,
            depth: [0.0; TILE_AREA],
            tile_x,
            tile_y,
            width: width.min(TILE),
            height: height.min(TILE),
            z_max: 0.0,
            dirty: Rect::EMPTY,
        }
    }

    /// Clear the tile depth buffer to `0.0` and reset the dirty rect.
    pub fn clear_depth(&mut self) {
        self.depth.fill(0.0);
        self.z_max = 0.0;
        self.dirty = Rect::EMPTY;
    }

    #[inline]
    fn in_tile(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && (x as u32) < self.width && (y as u32) < self.height
    }

    #[inline]
    fn depth_index(x: i32, y: i32) -> usize {
        (y as usize) * (TILE as usize) + (x as usize)
    }

    /// Write one tile-local pixel.
    pub fn write(&mut self, x: i32, y: i32, color: u32) {
        if !self.in_tile(x, y) {
            return;
        }
        let off =
            (self.tile_y as usize + y as usize) * self.stride + (self.tile_x as usize + x as usize);
        // SAFETY: `new` guarantees the tile rectangle lies inside the
        // framebuffer, and `in_tile` keeps the offset inside the tile.
        unsafe {
            self.color.add(off).write(color);
        }
    }

    /// Read one tile-local pixel (returns `0` outside the tile).
    pub fn pixel_at(&self, x: i32, y: i32) -> u32 {
        if !self.in_tile(x, y) {
            return 0;
        }
        let off =
            (self.tile_y as usize + y as usize) * self.stride + (self.tile_x as usize + x as usize);
        // SAFETY: see `write`.
        unsafe { self.color.add(off).read() }
    }

    /// Depth at a tile-local pixel (`0.0` outside the tile).
    pub fn depth_at(&self, x: i32, y: i32) -> f32 {
        if self.in_tile(x, y) {
            self.depth[Self::depth_index(x, y)]
        } else {
            0.0
        }
    }

    /// Store depth at a tile-local pixel.
    pub fn set_depth(&mut self, x: i32, y: i32, z: f32) {
        if self.in_tile(x, y) {
            self.depth[Self::depth_index(x, y)] = z;
        }
    }
}

impl core::fmt::Debug for TileTarget {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TileTarget")
            .field("color", &self.color)
            .field("stride", &self.stride)
            .field("tile_x", &self.tile_x)
            .field("tile_y", &self.tile_y)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("z_max", &self.z_max)
            .field("dirty", &self.dirty)
            .finish_non_exhaustive()
    }
}

/// Index of `(tile_x, tile_y)` in a row-major tile grid.
#[must_use]
pub const fn tile_index(tile_x: u32, tile_y: u32, tiles_x: u32) -> usize {
    (tile_y as usize) * (tiles_x as usize) + (tile_x as usize)
}

/// Signed area (twice the triangle area) in 16.16 fixed point.
#[inline]
fn edge_fn(a: &Vtx, b: &Vtx, c: &Vtx) -> i64 {
    (i64::from(b.x) - i64::from(a.x)) * (i64::from(c.y) - i64::from(a.y))
        - (i64::from(b.y) - i64::from(a.y)) * (i64::from(c.x) - i64::from(a.x))
}

/// Front-facing triangle bbox clipped to the framebuffer.
///
/// Returns `None` for back-facing (`area <= 0`) or fully off-screen triangles.
#[must_use]
pub fn triangle_screen_bounds(tri: &TriRec, width: u32, height: u32) -> Option<Rect> {
    if width == 0 || height == 0 {
        return None;
    }
    let v = &tri.v;
    if edge_fn(&v[0], &v[1], &v[2]) <= 0 {
        return None;
    }

    let min_x = i64::from(v[0].x.min(v[1].x).min(v[2].x));
    let max_x = i64::from(v[0].x.max(v[1].x).max(v[2].x));
    let min_y = i64::from(v[0].y.min(v[1].y).min(v[2].y));
    let max_y = i64::from(v[0].y.max(v[1].y).max(v[2].y));

    // Pixel centres live at x + 0.5, so the conservative pixel range is
    // [floor(min), ceil(max) - 1].
    let x0 = min_x >> 8;
    let x1 = ((max_x + 255) >> 8) - 1;
    let y0 = min_y >> 8;
    let y1 = ((max_y + 255) >> 8) - 1;

    let w = i64::from(width);
    let h = i64::from(height);
    if x1 < 0 || y1 < 0 || x0 >= w || y0 >= h {
        return None;
    }
    let x0 = x0.max(0);
    let y0 = y0.max(0);
    let x1 = x1.min(w - 1);
    let y1 = y1.min(h - 1);
    if x0 > x1 || y0 > y1 {
        return None;
    }
    Some(Rect::new(
        x0 as i32,
        y0 as i32,
        (x1 - x0 + 1) as i32,
        (y1 - y0 + 1) as i32,
    ))
}

/// Top-left fill rule: an edge includes its `E == 0` pixels when it is a "top"
/// (horizontal, `+x`) or "left" (`+y`, screen-down) edge.
#[inline]
fn is_top_left(a: i64, b: i64) -> bool {
    b > 0 || (b == 0 && a > 0)
}

#[inline]
fn covered(e: i64, top_left: bool) -> bool {
    e > 0 || (e == 0 && top_left)
}

/// Rasterize one triangle into one tile.
///
/// Returns `true` if at least one fragment was shaded. Back-facing triangles,
/// triangles outside the tile, and fragments that fail early-Z are skipped.
pub fn rasterize_tri<S: Shade>(
    tri: &TriRec,
    shader: &S,
    target: &mut TileTarget,
    stats: &mut RasterStats,
) -> bool {
    let v = &tri.v;
    let area = edge_fn(&v[0], &v[1], &v[2]);
    if area <= 0 {
        return false;
    }

    // Raw screen bbox clipped to this tile.
    let min_x = i64::from(v[0].x.min(v[1].x).min(v[2].x));
    let max_x = i64::from(v[0].x.max(v[1].x).max(v[2].x));
    let min_y = i64::from(v[0].y.min(v[1].y).min(v[2].y));
    let max_y = i64::from(v[0].y.max(v[1].y).max(v[2].y));

    let tile_x = i64::from(target.tile_x);
    let tile_y = i64::from(target.tile_y);
    let tile_r = tile_x + i64::from(target.width) - 1;
    let tile_b = tile_y + i64::from(target.height) - 1;

    let px0 = (min_x >> 8).max(tile_x);
    let px1 = (((max_x + 255) >> 8) - 1).min(tile_r);
    let py0 = (min_y >> 8).max(tile_y);
    let py1 = (((max_y + 255) >> 8) - 1).min(tile_b);
    if px0 > px1 || py0 > py1 {
        return false;
    }

    stats.tris += 1;

    // Edge functions e0 = E(v0,v1), e1 = E(v1,v2), e2 = E(v2,v0).
    let a0 = i64::from(v[1].x) - i64::from(v[0].x);
    let b0 = i64::from(v[1].y) - i64::from(v[0].y);
    let a1 = i64::from(v[2].x) - i64::from(v[1].x);
    let b1 = i64::from(v[2].y) - i64::from(v[1].y);
    let a2 = i64::from(v[0].x) - i64::from(v[2].x);
    let b2 = i64::from(v[0].y) - i64::from(v[2].y);

    let cx = (px0 << 8) + 128;
    let cy = (py0 << 8) + 128;
    let mut row_e0 = a0 * (cy - i64::from(v[0].y)) - b0 * (cx - i64::from(v[0].x));
    let mut row_e1 = a1 * (cy - i64::from(v[1].y)) - b1 * (cx - i64::from(v[1].x));
    let mut row_e2 = a2 * (cy - i64::from(v[2].y)) - b2 * (cx - i64::from(v[2].x));

    // Fixed-point step per pixel: E += -b * 256 horizontally, +a * 256
    // vertically.
    let sx0 = -b0 * 256;
    let sx1 = -b1 * 256;
    let sx2 = -b2 * 256;
    let sy0 = a0 * 256;
    let sy1 = a1 * 256;
    let sy2 = a2 * 256;

    let tl0 = is_top_left(a0, b0);
    let tl1 = is_top_left(a1, b1);
    let tl2 = is_top_left(a2, b2);

    // Screen-space plane equations for z, u/w, v/w.
    let inv_scale = 1.0f32 / 256.0;
    let x0f = v[0].x as f32 * inv_scale;
    let y0f = v[0].y as f32 * inv_scale;
    let x1f = v[1].x as f32 * inv_scale;
    let y1f = v[1].y as f32 * inv_scale;
    let x2f = v[2].x as f32 * inv_scale;
    let y2f = v[2].y as f32 * inv_scale;

    let denom = (x1f - x0f) * (y2f - y0f) - (x2f - x0f) * (y1f - y0f);
    if !(denom > 0.0) {
        return false;
    }
    let inv_denom = 1.0 / denom;

    let dz1 = v[1].z - v[0].z;
    let dz2 = v[2].z - v[0].z;
    let dzdx = (dz1 * (y2f - y0f) - dz2 * (y1f - y0f)) * inv_denom;
    let dzdy = ((x1f - x0f) * dz2 - (x2f - x0f) * dz1) * inv_denom;

    let du1 = v[1].u - v[0].u;
    let du2 = v[2].u - v[0].u;
    let dudx = (du1 * (y2f - y0f) - du2 * (y1f - y0f)) * inv_denom;
    let dudy = ((x1f - x0f) * du2 - (x2f - x0f) * du1) * inv_denom;

    let dv1 = v[1].v - v[0].v;
    let dv2 = v[2].v - v[0].v;
    let dvdx = (dv1 * (y2f - y0f) - dv2 * (y1f - y0f)) * inv_denom;
    let dvdy = ((x1f - x0f) * dv2 - (x2f - x0f) * dv1) * inv_denom;

    let fx0 = px0 as f32 + 0.5 - x0f;
    let fy0 = py0 as f32 + 0.5 - y0f;
    let mut row_z = v[0].z + dzdx * fx0 + dzdy * fy0;
    let mut row_u = v[0].u + dudx * fx0 + dudy * fy0;
    let mut row_v = v[0].v + dvdx * fx0 + dvdy * fy0;

    let inv_area = 1.0f32 / area as f32;
    let texture = tri.tex != NO_TEXTURE;

    let mut any = false;
    let mut dirty_min_x = i32::MAX;
    let mut dirty_min_y = i32::MAX;
    let mut dirty_max_x = i32::MIN;
    let mut dirty_max_y = i32::MIN;

    for py in py0..=py1 {
        let mut e0 = row_e0;
        let mut e1 = row_e1;
        let mut e2 = row_e2;
        let mut z = row_z;
        let mut u = row_u;
        let mut vv = row_v;
        let ly = (py - tile_y) as i32;

        for px in px0..=px1 {
            if covered(e0, tl0) && covered(e1, tl1) && covered(e2, tl2) {
                stats.px_tested += 1;
                let lx = (px - tile_x) as i32;
                let di = TileTarget::depth_index(lx, ly);
                if z >= target.depth[di] {
                    let inv_w = z;
                    let (uu, vv2) = if inv_w.abs() > 1e-30 {
                        (u / inv_w, vv / inv_w)
                    } else {
                        (u, vv)
                    };
                    let bary = [
                        e1 as f32 * inv_area,
                        e2 as f32 * inv_area,
                        e0 as f32 * inv_area,
                    ];
                    let frag = Fragment {
                        x: px as i32,
                        y: py as i32,
                        z,
                        u: uu,
                        v: vv2,
                        inv_w,
                        bary,
                    };
                    let Some(src) = shader.shade_fragment(tri, &frag) else {
                        // Discarded fragment: no colour write, no depth update.
                        continue;
                    };
                    let dst = Rgba8::from_u32(target.pixel_at(lx, ly));
                    let out = src.blend_over(dst);
                    target.write(lx, ly, out.to_u32());
                    target.depth[di] = z;
                    if z > target.z_max {
                        target.z_max = z;
                    }
                    stats.px_shaded += 1;
                    if texture {
                        stats.tex_fetches += 1;
                    }
                    any = true;
                    dirty_min_x = dirty_min_x.min(lx);
                    dirty_min_y = dirty_min_y.min(ly);
                    dirty_max_x = dirty_max_x.max(lx);
                    dirty_max_y = dirty_max_y.max(ly);
                }
            }
            e0 += sx0;
            e1 += sx1;
            e2 += sx2;
            z += dzdx;
            u += dudx;
            vv += dvdx;
        }

        row_e0 += sy0;
        row_e1 += sy1;
        row_e2 += sy2;
        row_z += dzdy;
        row_u += dudy;
        row_v += dvdy;
    }

    if any {
        let rect = Rect::new(
            dirty_min_x,
            dirty_min_y,
            dirty_max_x - dirty_min_x + 1,
            dirty_max_y - dirty_min_y + 1,
        );
        target.dirty = target.dirty.union(rect);
    }
    any
}

/// Rasterize every triangle referenced by one tile, in the order given (which
/// the binner has sorted front-to-back by `depth_key`).
pub fn rasterize_tile_bin<S: Shade>(
    refs: &[u32],
    tris: &[TriRec],
    shader: &S,
    target: &mut TileTarget,
    stats: &mut RasterStats,
) {
    stats.tiles += 1;
    for &r in refs {
        if let Some(tri) = tris.get(r as usize) {
            rasterize_tri(tri, shader, target, stats);
        }
    }
}
