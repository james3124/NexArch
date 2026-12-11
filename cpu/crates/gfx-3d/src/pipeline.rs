//! Frustum culling, near-plane clipping, projection and triangle emission.
//!
//! [`build_triangles`] is the single entry point used by the engine. It turns
//! the instances of a [`Scene`] into the [`TriRec`] records consumed by
//! `gfx-raster` / `gfx-shade`.
//!
//! # Conventions
//!
//! * Screen space is `i32` 16.8 fixed point, origin top-left, `y` growing
//!   downward, clamped to a ±16k px guard band.
//! * `Vtx::z` is `1/w` (larger is nearer), matching the raster depth test.
//! * `Vtx::u`/`Vtx::v` are `u/w`/`v/w`.
//! * Triangles are emitted in `(a, c, b)` order so that front faces have a
//!   **positive** signed screen-space area, as required by `gfx-raster`
//!   (`(b.x-a.x)*(c.y-a.y) - (b.y-a.y)*(c.x-a.x) > 0`). Meshes themselves use
//!   the standard counter-clockwise-from-outside convention (see
//!   [`crate::mesh`]), so the flip lives here and nowhere else.
//! * `depth_key = 255 - clamp(1/w, 0, 1) * 255`, so `0` is nearest and bins
//!   sorted ascending are front-to-back.

use std::cell::RefCell;

use gfx_core::{Aabb, Mat4, Rgba8, Vec2, Vec3, Vec4};
use gfx_raster::{NO_TEXTURE, TriRec, Vtx};

use crate::camera::Camera;
use crate::scene::{FrameParams, RenderStats, Scene};

/// Fixed-point scale: 8 fractional bits.
const FIXED_SCALE: f32 = 256.0;
/// Largest fixed-point coordinate: the ±16k px guard band.
const FIXED_LIMIT: i32 = 16_384 * 256;

/// A vertex after the model/view/projection transform, before clipping.
#[derive(Clone, Copy, Debug, Default)]
struct ClipVert {
    pos: Vec4,
    uv: Vec2,
    color: Rgba8,
    normal: Vec3,
}

impl ClipVert {
    fn lerp(a: Self, b: Self, t: f32) -> Self {
        Self {
            pos: a.pos + (b.pos - a.pos) * t,
            uv: a.uv.lerp(b.uv, t),
            color: a.color.lerp(b.color, t),
            normal: a.normal.lerp(b.normal, t),
        }
    }
}

/// Reusable per-thread scratch for the transform/clip stage.
///
/// The engine calls [`build_triangles`], which reuses one `Pipeline` per
/// thread; the explicit `build` method is available for callers that want to
/// own the scratch (tests, offline tools, benchmarks).
#[derive(Default)]
pub struct Pipeline {
    /// Per-instance transformed vertices (reused across instances).
    xform: Vec<ClipVert>,
    /// Output of the near-plane clip for one triangle (at most 4 vertices).
    poly: Vec<ClipVert>,
}

impl Pipeline {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            xform: Vec::new(),
            poly: Vec::new(),
        }
    }

    /// Build the triangle list for one frame.
    ///
    /// `out` is cleared first and filled with front-facing, projected
    /// triangles, capped at `params.tier.params().max_visible_tris`.
    pub fn build(
        &mut self,
        scene: &Scene,
        camera: &Camera,
        params: &FrameParams,
        out: &mut Vec<TriRec>,
    ) -> RenderStats {
        out.clear();
        let mut stats = RenderStats::default();

        let viewport = params.viewport_rect();
        let max_tris = params.tier.params().max_visible_tris as usize;
        if viewport.is_empty() || max_tris == 0 {
            stats.submitted = u32::try_from(scene.instances.len()).unwrap_or(u32::MAX);
            stats.culled = stats.submitted;
            return stats;
        }

        let near = camera.near_plane();
        let vx = viewport.x as f32;
        let vy = viewport.y as f32;
        let vw = viewport.w as f32;
        let vh = viewport.h as f32;
        let planes = &camera.frustum;

        'instances: for inst in &scene.instances {
            stats.submitted = stats.submitted.saturating_add(1);

            let Some(mesh) = scene.meshes.get(inst.mesh) else {
                stats.culled = stats.culled.saturating_add(1);
                continue;
            };
            if mesh.is_empty() {
                stats.culled = stats.culled.saturating_add(1);
                continue;
            }
            if !instance_visible(planes, &mesh.bounds, &inst.transform) {
                stats.culled = stats.culled.saturating_add(1);
                continue;
            }

            // Transform every vertex exactly once for this instance.
            let mvp = camera.view_proj.mul_mat(inst.transform);
            self.xform.clear();
            self.xform.reserve(mesh.vertices.len());
            for v in &mesh.vertices {
                let pos = mvp.transform_vec4(v.position.to_vec4(1.0));
                let normal = transform_normal(&inst.transform, v.normal);
                self.xform.push(ClipVert {
                    pos,
                    uv: v.uv,
                    color: v.color,
                    normal,
                });
            }

            let tex = inst.texture.map_or(NO_TEXTURE, |h| h.to_raw());
            let mat = inst.material.0;

            for tri in mesh.indices.chunks_exact(3) {
                let (i0, i1, i2) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
                let (Some(&va), Some(&vb), Some(&vc)) =
                    (self.xform.get(i0), self.xform.get(i1), self.xform.get(i2))
                else {
                    // Malformed index: skip the triangle instead of panicking.
                    continue;
                };

                // Reverse the winding: (a, c, b) has positive screen area.
                self.clip_triangle(va, vc, vb, near);

                let count = self.poly.len();
                for k in 1..count.saturating_sub(1) {
                    if out.len() >= max_tris {
                        break 'instances;
                    }
                    if let Some(rec) = make_trirec(
                        self.poly[0],
                        self.poly[k],
                        self.poly[k + 1],
                        vx,
                        vy,
                        vw,
                        vh,
                        mat,
                        tex,
                    ) {
                        out.push(rec);
                    }
                }
            }
        }

        stats.tris = u32::try_from(out.len()).unwrap_or(u32::MAX);
        stats
    }

    /// Sutherland–Hodgman clip of one triangle against the near plane
    /// (`w > near`), writing the resulting polygon (0..=4 vertices) to
    /// `self.poly`.
    fn clip_triangle(&mut self, a: ClipVert, b: ClipVert, c: ClipVert, near: f32) {
        self.poly.clear();
        let tri = [a, b, c];
        for i in 0..3 {
            let cur = tri[i];
            let next = tri[(i + 1) % 3];
            let cur_in = cur.pos.w > near;
            let next_in = next.pos.w > near;
            if cur_in {
                self.poly.push(cur);
            }
            if cur_in != next_in {
                let dw = next.pos.w - cur.pos.w;
                let t = if dw.abs() > 1e-9 {
                    (near - cur.pos.w) / dw
                } else {
                    0.0
                };
                self.poly.push(ClipVert::lerp(cur, next, t.clamp(0.0, 1.0)));
            }
        }
    }
}

thread_local! {
    /// One scratch buffer per thread; no allocation after warm-up.
    static SCRATCH: RefCell<Pipeline> = RefCell::new(Pipeline::new());
}

/// Build the projected triangle list for one frame.
///
/// Culls instances against the camera frustum, near-plane clips, projects to
/// 16.8 screen space, backface-culls and emits [`TriRec`]s into `out` (which
/// is cleared first). Emission stops at the tier's `max_visible_tris`.
pub fn build_triangles(
    scene: &Scene,
    camera: &Camera,
    params: &FrameParams,
    out: &mut Vec<TriRec>,
) -> RenderStats {
    SCRATCH.with(|scratch| scratch.borrow_mut().build(scene, camera, params, out))
}

/// Sphere-vs-frustum test using the mesh AABB transformed to world space.
fn instance_visible(planes: &[Vec4; 6], bounds: &Aabb, model: &Mat4) -> bool {
    if bounds.is_empty() {
        return false;
    }
    let (mn, mx) = (bounds.min, bounds.max);
    let mut world_min = Vec3::splat(f32::INFINITY);
    let mut world_max = Vec3::splat(f32::NEG_INFINITY);
    for i in 0..8u32 {
        let p = Vec3::new(
            if i & 1 == 0 { mn.x } else { mx.x },
            if i & 2 == 0 { mn.y } else { mx.y },
            if i & 4 == 0 { mn.z } else { mx.z },
        );
        let w = model.transform_point(p);
        world_min = world_min.min(w);
        world_max = world_max.max(w);
    }
    let center = (world_min + world_max) * 0.5;
    let radius = (world_max - center).length();

    for plane in planes {
        let d = plane.x * center.x + plane.y * center.y + plane.z * center.z + plane.w;
        if d < -radius {
            return false;
        }
    }
    true
}

/// Transform a normal by the inverse-transpose of the model's upper 3x3
/// (correct under non-uniform scale), then normalize.
fn transform_normal(model: &Mat4, n: Vec3) -> Vec3 {
    let a = Vec3::new(model.cols[0].x, model.cols[0].y, model.cols[0].z);
    let b = Vec3::new(model.cols[1].x, model.cols[1].y, model.cols[1].z);
    let c = Vec3::new(model.cols[2].x, model.cols[2].y, model.cols[2].z);
    // Columns of the inverse-transpose are proportional to (b x c), (c x a),
    // (a x b); the scalar determinant drops out on normalization.
    let transformed = b.cross(c) * n.x + c.cross(a) * n.y + a.cross(b) * n.z;
    transformed.normalize()
}

#[allow(clippy::too_many_arguments)]
fn make_trirec(
    a: ClipVert,
    b: ClipVert,
    c: ClipVert,
    vx: f32,
    vy: f32,
    vw: f32,
    vh: f32,
    mat: u32,
    tex: u64,
) -> Option<TriRec> {
    let v0 = project(a, vx, vy, vw, vh)?;
    let v1 = project(b, vx, vy, vw, vh)?;
    let v2 = project(c, vx, vy, vw, vh)?;

    // Backface / degenerate test. Front faces have positive area in the
    // engine's y-down screen space.
    if signed_area(&v0, &v1, &v2) <= 0 {
        return None;
    }

    let z = (v0.z + v1.z + v2.z) / 3.0;
    let normal = ((a.normal + b.normal + c.normal) / 3.0).normalize();

    Some(TriRec {
        v: [v0, v1, v2],
        tex,
        mat,
        color: v0.color,
        normal: [normal.x, normal.y, normal.z],
        depth_key: depth_key(z),
        pad: [0; 3],
    })
}

/// Perspective divide and map NDC to 16.8 screen pixels (y down).
///
/// Near-plane clipping has already guaranteed `w >= near` (within rounding),
/// so the only rejection here is a non-positive or non-finite `w`.
fn project(v: ClipVert, vx: f32, vy: f32, vw: f32, vh: f32) -> Option<Vtx> {
    let w = v.pos.w;
    if !w.is_finite() || w <= 0.0 {
        return None;
    }
    let inv_w = 1.0 / w;
    let nx = v.pos.x * inv_w;
    let ny = v.pos.y * inv_w;
    if !nx.is_finite() || !ny.is_finite() {
        return None;
    }
    let sx = vx + (nx * 0.5 + 0.5) * vw;
    let sy = vy + (0.5 - ny * 0.5) * vh;
    Some(Vtx {
        x: to_fixed(sx),
        y: to_fixed(sy),
        z: inv_w,
        u: v.uv.x * inv_w,
        v: v.uv.y * inv_w,
        color: v.color.to_u32(),
    })
}

fn to_fixed(v: f32) -> i32 {
    let scaled = v * FIXED_SCALE;
    if !scaled.is_finite() {
        return 0;
    }
    let limit = FIXED_LIMIT as f32;
    scaled.round().clamp(-limit, limit) as i32
}

/// Signed screen-space area, positive for front faces.
fn signed_area(a: &Vtx, b: &Vtx, c: &Vtx) -> i64 {
    let abx = i64::from(b.x) - i64::from(a.x);
    let aby = i64::from(b.y) - i64::from(a.y);
    let acx = i64::from(c.x) - i64::from(a.x);
    let acy = i64::from(c.y) - i64::from(a.y);
    abx * acy - aby * acx
}

/// `depth_key = 255 - clamp(1/w, 0, 1) * 255`; `0` is nearest.
fn depth_key(inv_w: f32) -> u8 {
    let t = if inv_w.is_finite() {
        inv_w.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (255.0 - t * 255.0).round().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::{Mesh, Vertex};
    use crate::scene::{FrameParams, Instance, Scene};
    use gfx_core::Tier;

    fn test_camera() -> Camera {
        Camera::new(
            Vec3::new(0.0, 0.0, 5.0),
            Vec3::ZERO,
            Vec3::new(0.0, 1.0, 0.0),
            60f32.to_radians(),
            0.1,
            100.0,
        )
    }

    fn camera_at_origin() -> Camera {
        Camera::new(
            Vec3::ZERO,
            Vec3::new(0.0, 0.0, -1.0),
            Vec3::new(0.0, 1.0, 0.0),
            60f32.to_radians(),
            0.1,
            100.0,
        )
    }

    fn params(w: u32, h: u32) -> FrameParams {
        FrameParams::full(w, h, Tier::Q2)
    }

    fn scene_with(mesh: Mesh, transform: Mat4) -> Scene {
        let mut scene = Scene::new();
        let h = scene.add_mesh(mesh);
        scene.add_instance(Instance::new(h, transform));
        scene
    }

    fn tri_mesh(points: [Vec3; 3]) -> Mesh {
        let verts = points
            .iter()
            .map(|p| Vertex::new(*p, Vec3::new(0.0, 0.0, 1.0), Vec2::ZERO, Rgba8::WHITE))
            .collect();
        Mesh::new(verts, vec![0, 1, 2])
    }

    #[test]
    fn cube_from_front_emits_two_front_faces() {
        let cam = test_camera();
        let scene = scene_with(Mesh::cube(2.0), Mat4::IDENTITY);
        let mut out = Vec::new();
        let stats = build_triangles(&scene, &cam, &params(640, 480), &mut out);
        assert_eq!(stats.submitted, 1);
        assert_eq!(stats.culled, 0);
        assert_eq!(stats.tris, 2, "only the +Z face should be front-facing");
        assert_eq!(out.len(), 2);
        for rec in &out {
            assert!(signed_area(&rec.v[0], &rec.v[1], &rec.v[2]) > 0);
        }
    }

    #[test]
    fn centered_geometry_projects_to_screen_center() {
        let cam = test_camera();
        // Centroid at the origin, front-facing (+Z normal).
        let mesh = tri_mesh([
            Vec3::new(-0.5, -0.288_675, 0.0),
            Vec3::new(0.5, -0.288_675, 0.0),
            Vec3::new(0.0, 0.577_35, 0.0),
        ]);
        let scene = scene_with(mesh, Mat4::IDENTITY);
        let mut out = Vec::new();
        let stats = build_triangles(&scene, &cam, &params(640, 480), &mut out);
        assert_eq!(stats.tris, 1);
        let tri = out[0];
        let cx = (i64::from(tri.v[0].x) + i64::from(tri.v[1].x) + i64::from(tri.v[2].x)) / 3;
        let cy = (i64::from(tri.v[0].y) + i64::from(tri.v[1].y) + i64::from(tri.v[2].y)) / 3;
        // Screen centre is (320, 240) -> (81920, 61440) in 16.8.
        assert!((cx - 81_920).abs() <= 256, "cx = {cx}");
        assert!((cy - 61_440).abs() <= 256, "cy = {cy}");
    }

    #[test]
    fn instance_behind_camera_is_culled() {
        let cam = test_camera(); // at +Z looking toward -Z
        let scene = scene_with(
            Mesh::cube(2.0),
            Mat4::translation(Vec3::new(0.0, 0.0, 10.0)),
        );
        let mut out = Vec::new();
        let stats = build_triangles(&scene, &cam, &params(640, 480), &mut out);
        assert_eq!(stats.submitted, 1);
        assert_eq!(stats.culled, 1);
        assert_eq!(stats.tris, 0);
        assert!(out.is_empty());
    }

    #[test]
    fn instance_off_to_the_side_is_culled() {
        let cam = test_camera();
        let scene = scene_with(
            Mesh::cube(1.0),
            Mat4::translation(Vec3::new(100.0, 0.0, 0.0)),
        );
        let mut out = Vec::new();
        let stats = build_triangles(&scene, &cam, &params(640, 480), &mut out);
        assert_eq!(stats.culled, 1);
        assert_eq!(stats.tris, 0);
    }

    #[test]
    fn near_plane_crossing_triangle_is_clipped_to_two() {
        let cam = camera_at_origin(); // near = 0.1
        // Two vertices in front of the near plane, one behind it (w = 0.05).
        let mesh = tri_mesh([
            Vec3::new(-0.2, -0.2, -1.0),
            Vec3::new(0.2, -0.2, -1.0),
            Vec3::new(0.0, 0.2, -0.05),
        ]);
        let scene = scene_with(mesh, Mat4::IDENTITY);
        let mut out = Vec::new();
        let stats = build_triangles(&scene, &cam, &params(640, 480), &mut out);
        assert_eq!(
            stats.culled, 0,
            "AABB straddles the near plane, must not cull"
        );
        assert_eq!(
            stats.tris, 2,
            "one clipped triangle becomes a quad -> 2 tris"
        );
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn fully_inside_triangle_is_not_clipped() {
        let cam = camera_at_origin();
        let mesh = tri_mesh([
            Vec3::new(-0.2, -0.2, -1.0),
            Vec3::new(0.2, -0.2, -1.0),
            Vec3::new(0.0, 0.2, -1.0),
        ]);
        let scene = scene_with(mesh, Mat4::IDENTITY);
        let mut out = Vec::new();
        let stats = build_triangles(&scene, &cam, &params(640, 480), &mut out);
        assert_eq!(stats.tris, 1);
    }

    #[test]
    fn backface_is_rejected() {
        let cam = test_camera();
        // Clockwise-from-outside winding -> geometric normal -Z, facing away.
        let verts = vec![
            Vertex::new(
                Vec3::new(-0.5, -0.5, 0.0),
                Vec3::new(0.0, 0.0, -1.0),
                Vec2::ZERO,
                Rgba8::WHITE,
            ),
            Vertex::new(
                Vec3::new(0.5, -0.5, 0.0),
                Vec3::new(0.0, 0.0, -1.0),
                Vec2::ZERO,
                Rgba8::WHITE,
            ),
            Vertex::new(
                Vec3::new(0.0, 0.5, 0.0),
                Vec3::new(0.0, 0.0, -1.0),
                Vec2::ZERO,
                Rgba8::WHITE,
            ),
        ];
        let mesh = Mesh::new(verts, vec![0, 2, 1]);
        let scene = scene_with(mesh, Mat4::IDENTITY);
        let mut out = Vec::new();
        let stats = build_triangles(&scene, &cam, &params(640, 480), &mut out);
        assert_eq!(stats.tris, 0);
    }

    #[test]
    fn depth_key_orders_near_before_far() {
        let cam = camera_at_origin();
        let verts = vec![
            // near triangle at z = -1 (w = 1 -> 1/w = 1)
            Vertex::new(
                Vec3::new(-0.2, -0.2, -1.0),
                Vec3::new(0.0, 0.0, 1.0),
                Vec2::ZERO,
                Rgba8::WHITE,
            ),
            Vertex::new(
                Vec3::new(0.2, -0.2, -1.0),
                Vec3::new(0.0, 0.0, 1.0),
                Vec2::ZERO,
                Rgba8::WHITE,
            ),
            Vertex::new(
                Vec3::new(0.0, 0.2, -1.0),
                Vec3::new(0.0, 0.0, 1.0),
                Vec2::ZERO,
                Rgba8::WHITE,
            ),
            // far triangle at z = -20 (w = 20 -> 1/w = 0.05)
            Vertex::new(
                Vec3::new(-4.0, -4.0, -20.0),
                Vec3::new(0.0, 0.0, 1.0),
                Vec2::ZERO,
                Rgba8::WHITE,
            ),
            Vertex::new(
                Vec3::new(4.0, -4.0, -20.0),
                Vec3::new(0.0, 0.0, 1.0),
                Vec2::ZERO,
                Rgba8::WHITE,
            ),
            Vertex::new(
                Vec3::new(0.0, 4.0, -20.0),
                Vec3::new(0.0, 0.0, 1.0),
                Vec2::ZERO,
                Rgba8::WHITE,
            ),
        ];
        let mesh = Mesh::new(verts, vec![0, 1, 2, 3, 4, 5]);
        let scene = scene_with(mesh, Mat4::IDENTITY);
        let mut out = Vec::new();
        let stats = build_triangles(&scene, &cam, &params(640, 480), &mut out);
        assert_eq!(stats.tris, 2);
        let near = out[0];
        let far = out[1];
        assert_eq!(near.depth_key, 0, "1/w = 1 -> nearest bucket");
        assert!(far.depth_key > 200, "far key = {}", far.depth_key);
        assert!(near.depth_key < far.depth_key);
        // Vtx::z is 1/w.
        assert!((near.v[0].z - 1.0).abs() < 1e-4);
        assert!((far.v[0].z - 0.05).abs() < 1e-4);
    }

    #[test]
    fn max_visible_tris_is_clamped() {
        let cam = Camera::new(
            Vec3::new(0.0, 10.0, 0.0),
            Vec3::ZERO,
            Vec3::new(0.0, 0.0, -1.0),
            60f32.to_radians(),
            0.1,
            100.0,
        );
        // 101 * 101 * 2 = 20402 triangles, all facing up toward the camera.
        let mesh = Mesh::plane(10.0, 101);
        assert!(mesh.triangle_count() > 20_000);
        let scene = scene_with(mesh, Mat4::IDENTITY);
        let mut out = Vec::new();
        let stats = build_triangles(
            &scene,
            &cam,
            &FrameParams::full(640, 480, Tier::Q0),
            &mut out,
        );
        assert_eq!(stats.tris, 20_000);
        assert_eq!(out.len(), 20_000);
    }

    #[test]
    fn out_is_cleared_before_rebuild() {
        let cam = test_camera();
        let scene = scene_with(Mesh::cube(2.0), Mat4::IDENTITY);
        let mut out = Vec::new();
        let first = build_triangles(&scene, &cam, &params(640, 480), &mut out);
        assert_eq!(out.len(), first.tris as usize);
        let empty = Scene::new();
        let stats = build_triangles(&empty, &cam, &params(640, 480), &mut out);
        assert!(out.is_empty());
        assert_eq!(stats.tris, 0);
        assert_eq!(stats.submitted, 0);
    }

    #[test]
    fn missing_mesh_is_counted_as_culled() {
        let cam = test_camera();
        let mut scene = Scene::new();
        let h = scene.add_mesh(Mesh::cube(1.0));
        scene.meshes.remove(h);
        scene.add_instance(Instance::new(h, Mat4::IDENTITY));
        let mut out = Vec::new();
        let stats = build_triangles(&scene, &cam, &params(640, 480), &mut out);
        assert_eq!(stats.submitted, 1);
        assert_eq!(stats.culled, 1);
        assert_eq!(stats.tris, 0);
    }

    #[test]
    fn normal_transform_handles_nonuniform_scale() {
        let model = Mat4::scaling(Vec3::new(2.0, 1.0, 1.0));
        let n = transform_normal(&model, Vec3::new(1.0, 1.0, 0.0));
        let expected = Vec3::new(0.5, 1.0, 0.0).normalize();
        assert!((n.x - expected.x).abs() < 1e-4, "n = {n:?}");
        assert!((n.y - expected.y).abs() < 1e-4, "n = {n:?}");
        assert!(n.z.abs() < 1e-4);
    }

    #[test]
    fn depth_key_matches_contract() {
        assert_eq!(depth_key(1.0), 0);
        assert_eq!(depth_key(0.0), 255);
        assert_eq!(depth_key(2.0), 0);
        assert_eq!(depth_key(-1.0), 255);
        assert!(depth_key(0.5) < depth_key(0.25));
    }
}
