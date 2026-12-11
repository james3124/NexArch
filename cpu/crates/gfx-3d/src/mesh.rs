//! Vertex format, indexed meshes, and procedural primitives.
//!
//! # Winding and normals
//!
//! Every mesh produced here winds its triangles **counter-clockwise as seen
//! from outside** the surface, so the geometric normal
//! `(b - a) x (c - a)` agrees with the stored outward [`Vertex::normal`].
//!
//! `gfx-raster` keeps triangles whose signed screen-space area is positive
//! (`(b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x) > 0`) in a
//! y-down screen space. With a right-handed camera that is the opposite
//! orientation, so [`crate::build_triangles`] emits each triangle in
//! `(a, c, b)` order. Keeping the mesh format in the standard convention means
//! meshes can be authored by any tool and the single orientation flip lives in
//! the pipeline (see `pipeline.rs`).

use std::f32::consts::{PI, TAU};

use gfx_core::{Aabb, Rgba8, Vec2, Vec3};

/// A single mesh vertex.
///
/// Layout is `position (12 B) + normal (12 B) + uv (8 B) + color (4 B)`; the
/// engine stores vertices AoS here and converts to SoA only inside the
/// transform stage when that becomes profitable.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vertex {
    pub position: Vec3,
    pub normal: Vec3,
    pub uv: Vec2,
    pub color: Rgba8,
}

impl Vertex {
    #[must_use]
    pub const fn new(position: Vec3, normal: Vec3, uv: Vec2, color: Rgba8) -> Self {
        Self {
            position,
            normal,
            uv,
            color,
        }
    }

    #[must_use]
    pub const fn with_uv(position: Vec3, normal: Vec3, u: f32, v: f32) -> Self {
        Self::new(position, normal, Vec2::new(u, v), Rgba8::WHITE)
    }
}

impl Default for Vertex {
    fn default() -> Self {
        Self {
            position: Vec3::ZERO,
            normal: Vec3::new(0.0, 0.0, 1.0),
            uv: Vec2::ZERO,
            color: Rgba8::WHITE,
        }
    }
}

/// An indexed triangle mesh with a cached world-space (model-space) AABB.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mesh {
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
    pub bounds: Aabb,
}

impl Mesh {
    /// Build a mesh and compute its bounds from the vertex positions.
    ///
    /// Indices are stored verbatim; out-of-range indices are ignored by the
    /// pipeline rather than panicking, so malformed data degrades instead of
    /// aborting a frame.
    #[must_use]
    pub fn new(vertices: Vec<Vertex>, indices: Vec<u32>) -> Self {
        let mut bounds = Aabb::EMPTY;
        for v in &vertices {
            bounds.expand_point(v.position);
        }
        Self {
            vertices,
            indices,
            bounds,
        }
    }

    /// Recompute [`Mesh::bounds`] after mutating vertex positions.
    pub fn recompute_bounds(&mut self) {
        let mut bounds = Aabb::EMPTY;
        for v in &self.vertices {
            bounds.expand_point(v.position);
        }
        self.bounds = bounds;
    }

    /// Number of triangles (indices are consumed three at a time).
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.vertices.is_empty() || self.indices.len() < 3
    }

    /// Axis-aligned cube centred at the origin with edge length `size`.
    ///
    /// 24 vertices (4 per face) so each face has a flat normal and a full
    /// 0..1 UV quad; 36 indices = 12 triangles.
    #[must_use]
    pub fn cube(size: f32) -> Self {
        let half = size.abs() * 0.5;
        let mut vertices = Vec::with_capacity(24);
        let mut indices = Vec::with_capacity(36);

        // (normal, u axis, v axis) with u x v == normal, so the corner order
        // below is counter-clockwise seen from outside.
        let faces: [(Vec3, Vec3, Vec3); 6] = [
            (
                Vec3::new(1.0, 0.0, 0.0),
                Vec3::new(0.0, 1.0, 0.0),
                Vec3::new(0.0, 0.0, 1.0),
            ),
            (
                Vec3::new(-1.0, 0.0, 0.0),
                Vec3::new(0.0, 0.0, 1.0),
                Vec3::new(0.0, 1.0, 0.0),
            ),
            (
                Vec3::new(0.0, 1.0, 0.0),
                Vec3::new(0.0, 0.0, 1.0),
                Vec3::new(1.0, 0.0, 0.0),
            ),
            (
                Vec3::new(0.0, -1.0, 0.0),
                Vec3::new(1.0, 0.0, 0.0),
                Vec3::new(0.0, 0.0, 1.0),
            ),
            (
                Vec3::new(0.0, 0.0, 1.0),
                Vec3::new(1.0, 0.0, 0.0),
                Vec3::new(0.0, 1.0, 0.0),
            ),
            (
                Vec3::new(0.0, 0.0, -1.0),
                Vec3::new(0.0, 1.0, 0.0),
                Vec3::new(1.0, 0.0, 0.0),
            ),
        ];

        for (normal, u, v) in faces {
            let center = normal * half;
            let corners = [
                center + (u * -half) + (v * -half),
                center + (u * half) + (v * -half),
                center + (u * half) + (v * half),
                center + (u * -half) + (v * half),
            ];
            let uvs = [
                Vec2::new(0.0, 1.0),
                Vec2::new(1.0, 1.0),
                Vec2::new(1.0, 0.0),
                Vec2::new(0.0, 0.0),
            ];
            let Ok(base) = u32::try_from(vertices.len()) else {
                return Self::new(vertices, indices);
            };
            for (corner, uv) in corners.iter().zip(uvs) {
                vertices.push(Vertex::new(*corner, normal, uv, Rgba8::WHITE));
            }
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }

        Self::new(vertices, indices)
    }

    /// Horizontal (`XZ`) plane centred at the origin with edge length `size`
    /// and `subdiv` subdivisions per side. Normal points up (`+Y`).
    #[must_use]
    pub fn plane(size: f32, subdiv: u32) -> Self {
        let n = subdiv.clamp(1, 256);
        let half = size.abs() * 0.5;
        let step = (half * 2.0) / n as f32;
        let side = n + 1;
        let mut vertices = Vec::with_capacity((side * side) as usize);
        for j in 0..=n {
            let z = -half + j as f32 * step;
            for i in 0..=n {
                let x = -half + i as f32 * step;
                vertices.push(Vertex::new(
                    Vec3::new(x, 0.0, z),
                    Vec3::new(0.0, 1.0, 0.0),
                    Vec2::new(i as f32 / n as f32, j as f32 / n as f32),
                    Rgba8::WHITE,
                ));
            }
        }

        let mut indices = Vec::with_capacity((n * n * 6) as usize);
        for j in 0..n {
            for i in 0..n {
                let a = j * side + i;
                let b = a + 1;
                let c = a + side + 1;
                let d = a + side;
                // (a, c, b) and (a, d, c) both have (b-a) x (c-a) = +Y.
                indices.extend_from_slice(&[a, c, b, a, d, c]);
            }
        }

        Self::new(vertices, indices)
    }

    /// UV sphere centred at the origin. `segments` is the number of longitude
    /// divisions (clamped to 3..=256) and `rings` the latitude divisions
    /// (clamped to 2..=256).
    ///
    /// Pole rings contain degenerate (zero-area) triangles; the pipeline
    /// discards them with the backface/degenerate test.
    #[must_use]
    pub fn sphere(radius: f32, segments: u32, rings: u32) -> Self {
        let seg = segments.clamp(3, 256);
        let ring = rings.clamp(2, 256);
        let r = radius.abs();
        let row = seg + 1;

        let mut vertices = Vec::with_capacity(((seg + 1) * (ring + 1)) as usize);
        for ri in 0..=ring {
            let phi = PI * (ri as f32) / (ring as f32);
            let (sin_phi, cos_phi) = phi.sin_cos();
            for si in 0..=seg {
                let theta = TAU * (si as f32) / (seg as f32);
                let (sin_t, cos_t) = theta.sin_cos();
                let normal = Vec3::new(sin_phi * cos_t, cos_phi, sin_phi * sin_t);
                vertices.push(Vertex::new(
                    normal * r,
                    normal,
                    Vec2::new(si as f32 / seg as f32, ri as f32 / ring as f32),
                    Rgba8::WHITE,
                ));
            }
        }

        let mut indices = Vec::with_capacity((seg * ring * 6) as usize);
        for ri in 0..ring {
            for si in 0..seg {
                let a = ri * row + si;
                let b = a + 1;
                let c = a + row;
                let d = c + 1;
                // Outward-facing: (a,b,d) and (a,d,c).
                indices.extend_from_slice(&[a, b, d, a, d, c]);
            }
        }

        Self::new(vertices, indices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(a: f32, b: f32, eps: f32) {
        assert!((a - b).abs() <= eps, "{a} != {b} (eps {eps})");
    }

    #[test]
    fn cube_has_twelve_triangles_and_expected_bounds() {
        let m = Mesh::cube(2.0);
        assert_eq!(m.vertices.len(), 24);
        assert_eq!(m.indices.len(), 36);
        assert_eq!(m.triangle_count(), 12);
        assert_close(m.bounds.min.x, -1.0, 1e-6);
        assert_close(m.bounds.min.y, -1.0, 1e-6);
        assert_close(m.bounds.min.z, -1.0, 1e-6);
        assert_close(m.bounds.max.x, 1.0, 1e-6);
        assert_close(m.bounds.max.y, 1.0, 1e-6);
        assert_close(m.bounds.max.z, 1.0, 1e-6);
        assert!(!m.bounds.is_empty());
    }

    #[test]
    fn cube_normals_and_winding_are_outward() {
        let m = Mesh::cube(2.0);
        for tri in m.indices.chunks_exact(3) {
            let a = m.vertices[tri[0] as usize];
            let b = m.vertices[tri[1] as usize];
            let c = m.vertices[tri[2] as usize];
            let geometric = (b.position - a.position)
                .cross(c.position - a.position)
                .normalize();
            // Stored normal agrees with the geometric normal ...
            assert!(
                geometric.dot(a.normal) > 0.99,
                "normal mismatch {geometric:?} vs {:?}",
                a.normal
            );
            // ... and points away from the cube centre.
            let face_center = (a.position + b.position + c.position) / 3.0;
            assert!(face_center.dot(a.normal) > 0.0, "normal points inward");
        }
    }

    #[test]
    fn plane_has_nonzero_vertices_and_sane_bounds() {
        let m = Mesh::plane(4.0, 2);
        assert_eq!(m.vertices.len(), 9);
        assert_eq!(m.indices.len(), 24);
        assert_eq!(m.triangle_count(), 8);
        assert_close(m.bounds.min.x, -2.0, 1e-6);
        assert_close(m.bounds.max.x, 2.0, 1e-6);
        assert_close(m.bounds.min.z, -2.0, 1e-6);
        assert_close(m.bounds.max.z, 2.0, 1e-6);
        assert_close(m.bounds.min.y, 0.0, 1e-6);
        assert_close(m.bounds.max.y, 0.0, 1e-6);
        for v in &m.vertices {
            assert_close(v.normal.y, 1.0, 1e-6);
        }
        // Every triangle faces up.
        for tri in m.indices.chunks_exact(3) {
            let a = m.vertices[tri[0] as usize].position;
            let b = m.vertices[tri[1] as usize].position;
            let c = m.vertices[tri[2] as usize].position;
            assert!((b - a).cross(c - a).y > 0.0);
        }
    }

    #[test]
    fn plane_subdiv_is_clamped() {
        let m = Mesh::plane(1.0, 0);
        assert_eq!(m.vertices.len(), 4);
        assert_eq!(m.triangle_count(), 2);
    }

    #[test]
    fn sphere_has_nonzero_vertices_and_sane_bounds() {
        let r = 1.5;
        let m = Mesh::sphere(r, 16, 8);
        assert_eq!(m.vertices.len(), 17 * 9);
        assert_eq!(m.triangle_count(), 16 * 8 * 2);
        assert!(!m.bounds.is_empty());
        // Every bound is inside the sphere and the extremes reach it.
        assert!(m.bounds.min.x >= -r - 1e-4 && m.bounds.max.x <= r + 1e-4);
        assert!(m.bounds.min.y >= -r - 1e-4 && m.bounds.max.y <= r + 1e-4);
        assert!(m.bounds.min.z >= -r - 1e-4 && m.bounds.max.z <= r + 1e-4);
        assert_close(m.bounds.max.y, r, 1e-4);
        assert_close(m.bounds.min.y, -r, 1e-4);
        for v in &m.vertices {
            assert_close(v.position.length(), r, 1e-4);
            assert_close(v.normal.length(), 1.0, 1e-4);
            assert!(v.normal.dot(v.position) > 0.0);
        }
    }

    #[test]
    fn sphere_winding_is_outward() {
        let m = Mesh::sphere(1.0, 12, 6);
        for tri in m.indices.chunks_exact(3) {
            let a = m.vertices[tri[0] as usize].position;
            let b = m.vertices[tri[1] as usize].position;
            let c = m.vertices[tri[2] as usize].position;
            let n = (b - a).cross(c - a);
            if n.length() < 1e-6 {
                continue; // pole degenerates
            }
            let centroid = (a + b + c) / 3.0;
            assert!(n.dot(centroid) > 0.0, "inward winding");
        }
    }

    #[test]
    fn empty_mesh_bounds_are_empty() {
        let m = Mesh::new(Vec::new(), Vec::new());
        assert!(m.bounds.is_empty());
        assert!(m.is_empty());
    }
}
