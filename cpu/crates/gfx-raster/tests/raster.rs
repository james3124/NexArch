//! Correctness tests for the tile binner and the edge-function rasterizer.
//!
//! The coverage oracle here is deliberately naive: it re-evaluates all three
//! edge functions at every pixel centre with the same 16.8 fill rule and
//! interpolates depth with the same plane equations, one pixel at a time.

// `TileTarget::new` is `unsafe` by design; the tests build targets over
// stack-owned `Vec<u32>` buffers.
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::collections::HashSet;

use gfx_core::{Rect, Rgba8};
use gfx_raster::{
    BinStats, Binner, Fragment, NO_TEXTURE, RasterStats, Shade, TileTarget, TriRec, Vtx,
    rasterize_tile_bin, rasterize_tri, tile_index, triangle_screen_bounds,
};

const PX: i32 = 256; // one pixel in 16.8

fn vtx(x: i32, y: i32, z: f32) -> Vtx {
    Vtx {
        x,
        y,
        z,
        u: 0.0,
        v: 0.0,
        color: 0,
    }
}

fn vtx_uv(x: i32, y: i32, z: f32, u: f32, v: f32) -> Vtx {
    Vtx {
        x,
        y,
        z,
        u,
        v,
        color: 0,
    }
}

fn tri(a: Vtx, b: Vtx, c: Vtx, color: u32, depth_key: u8) -> TriRec {
    TriRec {
        v: [a, b, c],
        tex: NO_TEXTURE,
        mat: 0,
        color,
        normal: [0.0, 0.0, 1.0],
        depth_key,
        pad: [0; 3],
    }
}

/// Opaque shader that just emits the triangle colour.
struct Solid;
impl Shade for Solid {
    fn shade(&self, tri: &TriRec, _frag: &Fragment) -> Rgba8 {
        Rgba8::from_u32(tri.color)
    }
}

/// Shader that records every shaded pixel.
#[derive(Default)]
struct Recorder {
    hits: RefCell<Vec<(i32, i32)>>,
}
impl Shade for Recorder {
    fn shade(&self, tri: &TriRec, frag: &Fragment) -> Rgba8 {
        self.hits.borrow_mut().push((frag.x, frag.y));
        Rgba8::from_u32(tri.color)
    }
}

/// Fresh zeroed framebuffer plus a tile target covering `[0,w) x [0,h)`.
fn make_target(buf: &mut Vec<u32>, w: u32, h: u32) -> TileTarget {
    buf.clear();
    buf.resize((w * h) as usize, 0);
    // SAFETY: `buf` is alive for the whole test and covers `w * h` pixels;
    // the tile covers exactly that rectangle and is not used concurrently.
    unsafe { TileTarget::new(buf.as_mut_ptr(), w as usize, 0, 0, w, h) }
}

fn make_tile(buf: &mut Vec<u32>, stride: usize, tx: u32, ty: u32, w: u32, h: u32) -> TileTarget {
    // SAFETY: callers keep `buf` alive and pass a tile inside it.
    unsafe { TileTarget::new(buf.as_mut_ptr(), stride, tx, ty, w, h) }
}

// ---------------------------------------------------------------------------
// Naive reference rasterizer
// ---------------------------------------------------------------------------

fn edge(a: &Vtx, b: &Vtx, c: &Vtx) -> i64 {
    (i64::from(b.x) - i64::from(a.x)) * (i64::from(c.y) - i64::from(a.y))
        - (i64::from(b.y) - i64::from(a.y)) * (i64::from(c.x) - i64::from(a.x))
}

fn edge_at(a: &Vtx, b: &Vtx, px: i32, py: i32) -> i64 {
    let cx = (i64::from(px) << 8) + 128;
    let cy = (i64::from(py) << 8) + 128;
    (i64::from(b.x) - i64::from(a.x)) * (cy - i64::from(a.y))
        - (i64::from(b.y) - i64::from(a.y)) * (cx - i64::from(a.x))
}

fn top_left(a: i64, b: i64) -> bool {
    b > 0 || (b == 0 && a > 0)
}

fn inside(e: i64, tl: bool) -> bool {
    e > 0 || (e == 0 && tl)
}

fn ref_depth(tri: &TriRec, px: i32, py: i32) -> f32 {
    let v = &tri.v;
    let x0 = v[0].x as f32 / 256.0;
    let y0 = v[0].y as f32 / 256.0;
    let x1 = v[1].x as f32 / 256.0;
    let y1 = v[1].y as f32 / 256.0;
    let x2 = v[2].x as f32 / 256.0;
    let y2 = v[2].y as f32 / 256.0;
    let denom = (x1 - x0) * (y2 - y0) - (x2 - x0) * (y1 - y0);
    let inv = 1.0 / denom;
    let dz1 = v[1].z - v[0].z;
    let dz2 = v[2].z - v[0].z;
    let dzdx = (dz1 * (y2 - y0) - dz2 * (y1 - y0)) * inv;
    let dzdy = ((x1 - x0) * dz2 - (x2 - x0) * dz1) * inv;
    v[0].z + dzdx * (px as f32 + 0.5 - x0) + dzdy * (py as f32 + 0.5 - y0)
}

struct Reference {
    color: Vec<u32>,
    depth: Vec<f32>,
}

fn reference(w: u32, h: u32, tris: &[TriRec]) -> Reference {
    let n = (w * h) as usize;
    let mut color = vec![0u32; n];
    let mut depth = vec![0f32; n];
    for t in tris {
        let v = &t.v;
        if edge(&v[0], &v[1], &v[2]) <= 0 {
            continue;
        }
        let min_x = i64::from(v[0].x.min(v[1].x).min(v[2].x));
        let max_x = i64::from(v[0].x.max(v[1].x).max(v[2].x));
        let min_y = i64::from(v[0].y.min(v[1].y).min(v[2].y));
        let max_y = i64::from(v[0].y.max(v[1].y).max(v[2].y));
        let x0 = min_x >> 8;
        let x1 = ((max_x + 255) >> 8) - 1;
        let y0 = min_y >> 8;
        let y1 = ((max_y + 255) >> 8) - 1;
        if x1 < 0 || y1 < 0 || x0 >= i64::from(w) || y0 >= i64::from(h) {
            continue;
        }
        let x0 = x0.max(0) as i32;
        let y0 = y0.max(0) as i32;
        let x1 = x1.min(i64::from(w) - 1) as i32;
        let y1 = y1.min(i64::from(h) - 1) as i32;

        let a0 = i64::from(v[1].x) - i64::from(v[0].x);
        let b0 = i64::from(v[1].y) - i64::from(v[0].y);
        let a1 = i64::from(v[2].x) - i64::from(v[1].x);
        let b1 = i64::from(v[2].y) - i64::from(v[1].y);
        let a2 = i64::from(v[0].x) - i64::from(v[2].x);
        let b2 = i64::from(v[0].y) - i64::from(v[2].y);
        let tl0 = top_left(a0, b0);
        let tl1 = top_left(a1, b1);
        let tl2 = top_left(a2, b2);

        for py in y0..=y1 {
            for px in x0..=x1 {
                let e0 = edge_at(&v[0], &v[1], px, py);
                let e1 = edge_at(&v[1], &v[2], px, py);
                let e2 = edge_at(&v[2], &v[0], px, py);
                if !(inside(e0, tl0) && inside(e1, tl1) && inside(e2, tl2)) {
                    continue;
                }
                let z = ref_depth(t, px, py);
                let idx = (py as usize) * (w as usize) + px as usize;
                if z >= depth[idx] {
                    depth[idx] = z;
                    color[idx] = t.color;
                }
            }
        }
    }
    Reference { color, depth }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn axis_aligned_triangle_fills_exactly() {
    let t = tri(
        vtx(0, 0, 0.5),
        vtx(8 * PX, 0, 0.5),
        vtx(0, 8 * PX, 0.5),
        0xFF_00_00_FF,
        0,
    );
    let mut buf = Vec::new();
    let mut target = make_target(&mut buf, 16, 16);
    let mut stats = RasterStats::default();
    let drew = rasterize_tri(&t, &Solid, &mut target, &mut stats);
    assert!(drew);
    assert_eq!(stats.px_shaded, 36);
    assert_eq!(stats.px_tested, 36);

    for y in 0..16 {
        for x in 0..16 {
            // Vertices at 8px; pixel centres on x + y == 7 lie exactly on the
            // hypotenuse, which is a "left" edge and is therefore included.
            let expect = x <= 7 && y <= 7 && x + y <= 7;
            let got = buf[y as usize * 16 + x as usize] != 0;
            assert_eq!(got, expect, "pixel ({x},{y})");
        }
    }
}

#[test]
fn shared_edge_shaded_once() {
    // Square [0,8)^2 split by the diagonal from (8,0) to (0,8).
    let t1 = tri(
        vtx(0, 0, 0.5),
        vtx(8 * PX, 0, 0.5),
        vtx(0, 8 * PX, 0.5),
        0xFF_00_00_FF,
        0,
    );
    let t2 = tri(
        vtx(8 * PX, 0, 0.5),
        vtx(8 * PX, 8 * PX, 0.5),
        vtx(0, 8 * PX, 0.5),
        0xFF_00_FF_00,
        0,
    );
    let mut buf = Vec::new();
    let mut target = make_target(&mut buf, 8, 8);
    let mut stats = RasterStats::default();
    let shader = Recorder::default();
    assert!(rasterize_tri(&t1, &shader, &mut target, &mut stats));
    assert!(rasterize_tri(&t2, &shader, &mut target, &mut stats));

    let hits = shader.hits.borrow();
    assert_eq!(hits.len(), 64, "each of the 64 pixels is shaded once");
    let unique: HashSet<_> = hits.iter().copied().collect();
    assert_eq!(unique.len(), 64, "no pixel is shaded twice");
    assert_eq!(stats.px_shaded, 64);

    for y in 0..8 {
        for x in 0..8 {
            assert_ne!(buf[y as usize * 8 + x as usize], 0, "gap at ({x},{y})");
        }
    }
}

#[test]
fn horizontal_shared_edge_shaded_once() {
    // Diamond split along the horizontal line y = 4.5, which passes through
    // the centres of row 4, so the fill rule actually has to decide.
    let ymid = 4 * PX + 128;
    let top = tri(
        vtx(0, ymid, 0.5),
        vtx(4 * PX, 128, 0.5),
        vtx(8 * PX, ymid, 0.5),
        0xFF_00_00_FF,
        0,
    );
    let bottom = tri(
        vtx(0, ymid, 0.5),
        vtx(8 * PX, ymid, 0.5),
        vtx(4 * PX, 8 * PX + 128, 0.5),
        0xFF_00_FF_00,
        0,
    );
    let mut buf = Vec::new();
    let mut target = make_target(&mut buf, 9, 9);
    let mut stats = RasterStats::default();
    let shader = Recorder::default();
    assert!(rasterize_tri(&top, &shader, &mut target, &mut stats));
    assert!(rasterize_tri(&bottom, &shader, &mut target, &mut stats));

    let hits = shader.hits.borrow();
    let unique: HashSet<_> = hits.iter().copied().collect();
    assert_eq!(hits.len(), unique.len(), "shared row shaded twice");
    let written = buf.iter().filter(|&&p| p != 0).count();
    assert_eq!(hits.len(), written, "no gaps along the shared row");
    // The shared row (y = 4) must be shaded by exactly one triangle.
    let row4 = hits.iter().filter(|(_, y)| *y == 4).count();
    assert_eq!(row4, 8, "row 4 has 8 shared pixels, each shaded once");
}

#[test]
fn backface_is_rejected() {
    // Clockwise on screen => negative area.
    let t = tri(
        vtx(0, 0, 0.5),
        vtx(0, 8 * PX, 0.5),
        vtx(8 * PX, 0, 0.5),
        0xFF_FF_FF_FF,
        0,
    );
    assert!(triangle_screen_bounds(&t, 16, 16).is_none());

    let mut buf = Vec::new();
    let mut target = make_target(&mut buf, 16, 16);
    let mut stats = RasterStats::default();
    let shader = Recorder::default();
    assert!(!rasterize_tri(&t, &shader, &mut target, &mut stats));
    assert!(shader.hits.borrow().is_empty());
    assert_eq!(stats.px_shaded, 0);
    assert!(target.dirty.is_empty());
    assert!(buf.iter().all(|&p| p == 0));
}

#[test]
fn depth_occlusion_is_order_independent() {
    let geom = |z: f32, color: u32| {
        tri(
            vtx(0, 0, z),
            vtx(16 * PX, 0, z),
            vtx(0, 16 * PX, z),
            color,
            0,
        )
    };
    let near = geom(0.9, 0xFF_00_00_FF);
    let far = geom(0.2, 0xFF_FF_00_00);

    let mut buf_far_first = Vec::new();
    {
        let mut target = make_target(&mut buf_far_first, 16, 16);
        let mut stats = RasterStats::default();
        rasterize_tri(&far, &Solid, &mut target, &mut stats);
        rasterize_tri(&near, &Solid, &mut target, &mut stats);
    }

    let mut buf_near_first = Vec::new();
    {
        let mut target = make_target(&mut buf_near_first, 16, 16);
        let mut stats = RasterStats::default();
        rasterize_tri(&near, &Solid, &mut target, &mut stats);
        rasterize_tri(&far, &Solid, &mut target, &mut stats);
    }

    assert_eq!(buf_far_first, buf_near_first);
    // Every covered pixel must hold the near colour.
    for y in 0..16 {
        for x in 0..16 {
            let idx = y * 16 + x;
            if buf_far_first[idx] != 0 {
                assert_eq!(buf_far_first[idx], 0xFF_00_00_FF, "near wins at ({x},{y})");
            }
        }
    }
    // And the near triangle really covers the lower-left half.
    assert_eq!(buf_far_first[0], 0xFF_00_00_FF);
    assert_eq!(buf_far_first[15 * 16 + 15], 0);
}

#[test]
fn binner_counts_and_sorts_by_depth_key() {
    let mut binner = Binner::new(100, 80, 32);
    assert_eq!(binner.tiles_x(), 4);
    assert_eq!(binner.tiles_y(), 3);
    binner.reserve(8);

    let tris = vec![
        tri(
            vtx(0, 0, 0.5),
            vtx(10 * PX, 0, 0.5),
            vtx(0, 10 * PX, 0.5),
            0xFF_00_00_FF,
            5,
        ),
        tri(
            vtx(40 * PX, 40 * PX, 0.5),
            vtx(70 * PX, 40 * PX, 0.5),
            vtx(40 * PX, 70 * PX, 0.5),
            0xFF_00_FF_00,
            1,
        ),
        tri(
            vtx(0, 0, 0.5),
            vtx(100 * PX, 0, 0.5),
            vtx(0, 80 * PX, 0.5),
            0xFF_00_00_FF,
            9,
        ),
        // Back-facing: no references.
        tri(
            vtx(0, 0, 0.5),
            vtx(0, 10 * PX, 0.5),
            vtx(10 * PX, 0, 0.5),
            0xFF_FF_FF_FF,
            2,
        ),
        // Fully off-screen: no references.
        tri(
            vtx(200 * PX, 200 * PX, 0.5),
            vtx(220 * PX, 200 * PX, 0.5),
            vtx(200 * PX, 220 * PX, 0.5),
            0xFF_FF_FF_FF,
            3,
        ),
    ];

    let stats = binner.bin(&tris);
    assert_eq!(
        stats.tris, 3,
        "only the three front-facing on-screen triangles bin"
    );
    assert_eq!(stats.refs, 1 + 4 + 12);
    assert_eq!(stats.tiles_touched, 12);
    assert_eq!(binner.refs().len(), 17);

    let bins = binner.bins();
    let total: u32 = bins.iter().map(|b| b.count).sum();
    assert_eq!(total, stats.refs);
    let mut expected_offset = 0;
    for b in bins {
        assert_eq!(b.offset, expected_offset);
        expected_offset += b.count;
    }

    // Every tile's references are non-decreasing in depth_key.
    for b in bins {
        let slice = &binner.refs()[b.offset as usize..(b.offset + b.count) as usize];
        let keys: Vec<u8> = slice.iter().map(|&i| tris[i as usize].depth_key).collect();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(keys, sorted, "tile bin is front-to-back");
    }

    // Tile (0,0) contains triangles 0 (key 5) and 2 (key 9), in that order.
    let t00 = &bins[tile_index(0, 0, 4)];
    let refs00 = &binner.refs()[t00.offset as usize..(t00.offset + t00.count) as usize];
    assert_eq!(refs00, &[0u32, 2u32]);

    // B's four tiles each hold B (key 1) then C (key 9).
    let t11 = &bins[tile_index(1, 1, 4)];
    let refs11 = &binner.refs()[t11.offset as usize..(t11.offset + t11.count) as usize];
    assert_eq!(refs11, &[1u32, 2u32]);

    // Nothing references the two rejected triangles.
    assert!(binner.refs().iter().all(|&i| (i as usize) < 3));
}

#[test]
fn binner_clips_tiles_at_screen_edge() {
    // 40x40 screen => 2x2 tiles of 32px, with partial tiles on the right/bottom.
    let mut binner = Binner::new(40, 40, 32);
    assert_eq!(binner.tiles_x(), 2);
    assert_eq!(binner.tiles_y(), 2);

    // Triangle sticks far past the right edge; screen clip keeps x <= 39.
    let t = tri(
        vtx(35 * PX, 0, 0.5),
        vtx(100 * PX, 0, 0.5),
        vtx(35 * PX, 30 * PX, 0.5),
        0xFF_00_00_FF,
        0,
    );
    let stats = binner.bin(&[t]);
    assert_eq!(stats.tris, 1);
    assert_eq!(stats.refs, 1);
    assert_eq!(stats.tiles_touched, 1);

    let bins = binner.bins();
    assert_eq!(bins[tile_index(1, 0, 2)].count, 1);
    for b in bins {
        assert!(b.offset + b.count <= 1);
    }

    // A triangle entirely past the right edge produces nothing.
    let off = tri(
        vtx(50 * PX, 0, 0.5),
        vtx(60 * PX, 0, 0.5),
        vtx(50 * PX, 10 * PX, 0.5),
        0xFF_00_00_FF,
        0,
    );
    let stats = binner.bin(&[off]);
    assert_eq!(stats.tris, 0);
    assert_eq!(stats.refs, 0);
    assert_eq!(stats.tiles_touched, 0);
}

#[test]
fn tile_clipping_dirty_rects() {
    // 64x32 framebuffer: two 32x32 tiles side by side.
    let w = 64u32;
    let h = 32u32;
    let mut buf = vec![0u32; (w * h) as usize];
    let t = tri(
        vtx(10 * PX, 5 * PX, 0.5),
        vtx(54 * PX, 5 * PX, 0.5),
        vtx(10 * PX, 25 * PX, 0.5),
        0xFF_00_00_FF,
        0,
    );

    let mut stats = RasterStats::default();
    let dirty0;
    let dirty1;
    {
        let mut target = make_tile(&mut buf, w as usize, 0, 0, 32, 32);
        assert!(rasterize_tri(&t, &Solid, &mut target, &mut stats));
        dirty0 = target.dirty;
    }
    {
        let mut target = make_tile(&mut buf, w as usize, 32, 0, 32, 32);
        assert!(rasterize_tri(&t, &Solid, &mut target, &mut stats));
        dirty1 = target.dirty;
    }

    // Oracle: bbox of covered pixels per tile.
    let reference = reference(w, h, &[t]);
    let bbox_of = |x_lo: i32, x_hi: i32| -> Rect {
        let mut min_x = i32::MAX;
        let mut min_y = i32::MAX;
        let mut max_x = i32::MIN;
        let mut max_y = i32::MIN;
        for y in 0..h as i32 {
            for x in x_lo..x_hi {
                let idx = (y as usize) * (w as usize) + x as usize;
                if reference.color[idx] != 0 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        if min_x > max_x {
            Rect::EMPTY
        } else {
            Rect::new(min_x - x_lo, min_y, max_x - min_x + 1, max_y - min_y + 1)
        }
    };

    assert_eq!(dirty0, bbox_of(0, 32), "left tile dirty rect");
    assert_eq!(dirty1, bbox_of(32, 64), "right tile dirty rect");
    assert!(dirty0.x + dirty0.w <= 32, "left tile stays inside its tile");
    assert!(dirty1.x >= 0 && dirty1.x + dirty1.w <= 32);
    // The triangle really does cross the boundary.
    assert!(dirty0.right() == 32);
    assert_eq!(dirty1.x, 0);

    // Union of the per-tile dirty rects equals the full reference bbox.
    let union = dirty0.union(dirty1.translate(32, 0));
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for y in 0..h as i32 {
        for x in 0..w as i32 {
            if reference.color[(y as usize) * (w as usize) + x as usize] != 0 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    assert_eq!(
        union,
        Rect::new(min_x, min_y, max_x - min_x + 1, max_y - min_y + 1)
    );
}

#[test]
fn random_triangles_match_reference() {
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) as u32
        }
        fn coord(&mut self) -> i32 {
            // -2px .. 34px in 16.8.
            (self.next() % (36 * 256) as u32) as i32 - 2 * PX
        }
        fn z(&mut self) -> f32 {
            (self.next() % 8 + 1) as f32 / 8.0
        }
    }

    let mut rng = Rng(0x1234_5678_9abc_def0);
    for seed in 0..400 {
        let n_tris = (rng.next() % 3 + 1) as usize;
        let mut tris = Vec::new();
        for k in 0..n_tris {
            let a = vtx(rng.coord(), rng.coord(), rng.z());
            let b = vtx(rng.coord(), rng.coord(), rng.z());
            let c = vtx(rng.coord(), rng.coord(), rng.z());
            let color = 0xFF00_0000 | (0x10 * (k as u32 + 1)) | ((seed as u32 & 0xF) << 8);
            tris.push(tri(a, b, c, color, (k * 17) as u8));
        }

        let mut buf = Vec::new();
        let mut target = make_target(&mut buf, 32, 32);
        let mut stats = RasterStats::default();
        for t in &tris {
            rasterize_tri(t, &Solid, &mut target, &mut stats);
        }

        let reference = reference(32, 32, &tris);
        for i in 0..32 * 32 {
            let x = i % 32;
            let y = i / 32;
            let covered_real = target.depth[y * 32 + x] > 0.0;
            let covered_ref = reference.color[i] != 0;
            assert_eq!(
                covered_real, covered_ref,
                "seed {seed} coverage mismatch at ({x},{y})"
            );
            if covered_ref {
                let dz = (target.depth[y * 32 + x] - reference.depth[i]).abs();
                assert!(
                    dz < 1e-4,
                    "seed {seed} depth mismatch at ({x},{y}): {} vs {}",
                    target.depth[y * 32 + x],
                    reference.depth[i]
                );
                assert_eq!(
                    buf[i], reference.color[i],
                    "seed {seed} colour mismatch at ({x},{y})"
                );
            }
        }
    }
}

#[test]
fn perspective_attributes_recover_uv() {
    // u/w and v/w are pre-divided; the fragment must get u and v back.
    let a = vtx_uv(0, 0, 1.0, 0.0, 0.0);
    let b = vtx_uv(8 * PX, 0, 1.0, 2.0, 0.0); // u/w = 2, 1/w = 1 => u = 2
    let c = vtx_uv(0, 8 * PX, 1.0, 0.0, 2.0);
    let t = tri(a, b, c, 0xFF_FF_FF_FF, 0);

    struct Probe(RefCell<Vec<(f32, f32, f32)>>);
    impl Shade for Probe {
        fn shade(&self, tri: &TriRec, frag: &Fragment) -> Rgba8 {
            self.0.borrow_mut().push((frag.u, frag.v, frag.inv_w));
            Rgba8::from_u32(tri.color)
        }
    }

    let mut buf = Vec::new();
    let mut target = make_target(&mut buf, 8, 8);
    let mut stats = RasterStats::default();
    let probe = Probe(RefCell::new(Vec::new()));
    rasterize_tri(&t, &probe, &mut target, &mut stats);
    let seen = probe.0.borrow();
    assert!(!seen.is_empty());
    for &(u, v, inv_w) in seen.iter() {
        assert!((inv_w - 1.0).abs() < 1e-5);
        assert!((0.0..=2.0).contains(&u));
        assert!((0.0..=2.0).contains(&v));
    }
}

#[test]
fn triangle_screen_bounds_clips_to_framebuffer() {
    let t = tri(
        vtx(-10 * PX, -10 * PX, 0.5),
        vtx(20 * PX, 0, 0.5),
        vtx(0, 20 * PX, 0.5),
        0xFF_FF_FF_FF,
        0,
    );
    let b = triangle_screen_bounds(&t, 16, 16).unwrap();
    assert_eq!(b, Rect::new(0, 0, 16, 16));
    assert_eq!(tile_index(1, 2, 4), 9);
    assert_eq!(BinStats::default().refs, 0);
}

#[test]
fn rasterize_tile_bin_visits_in_order() {
    let tris = vec![
        tri(
            vtx(0, 0, 0.5),
            vtx(16 * PX, 0, 0.5),
            vtx(0, 16 * PX, 0.5),
            0xFF_00_00_FF,
            2,
        ),
        tri(
            vtx(0, 0, 0.8),
            vtx(16 * PX, 0, 0.8),
            vtx(0, 16 * PX, 0.8),
            0xFF_00_FF_00,
            0,
        ),
    ];
    let mut buf = Vec::new();
    let mut target = make_target(&mut buf, 16, 16);
    let mut stats = RasterStats::default();
    rasterize_tile_bin(&[0, 1], &tris, &Solid, &mut target, &mut stats);
    assert_eq!(stats.tiles, 1);
    assert_eq!(stats.tris, 2);
    // The second triangle is nearer, so it wins.
    assert_eq!(buf[0], 0xFF_00_FF_00);
}
