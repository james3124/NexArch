//! Draw batching and mesh-template reuse (WP3.5).
//!
//! [`GraphicsDevice::present`](crate::GraphicsDevice::present) lowers the
//! recorded commands with a single rule:
//!
//! * consecutive [`D3DCommand::DrawTriangles`](crate::D3DCommand::DrawTriangles)
//!   with the same `(material, resolved texture)` key are merged into one
//!   mesh/instance run (indices re-based), so compatible draws submit once;
//! * any intervening clear, rect / transformed draw, or state / resource /
//!   barrier command flushes the current run — submission order is never
//!   reordered across a barrier;
//! * each materialised run first consults a [`MeshTemplateCache`]: when the
//!   exact same vertex/index payload was submitted before (a static scene
//!   re-presented every frame), the cached mesh (including its bounds) is
//!   reused instead of rebuilding it, and the hit is counted in
//!   [`MeshCacheStats`].
//!
//! [`plan_batches`] is the pure, device-free form of the same rule, used by
//! diagnostics and tests to predict the batching of a command list.

use gfx_3d::{Mesh, Vertex};

use crate::D3DCommand;

/// Batching counters for one presented frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BatchStats {
    /// `DrawTriangles` commands submitted.
    pub submitted_draws: u32,
    /// Runs actually materialised into the scene.
    pub batches: u32,
    /// Triangles in `DrawTriangles` submissions.
    pub triangles: u32,
    /// `DrawTransformed` triangles (screen-space paths).
    pub screen_triangles: u32,
    /// 2D rect ops.
    pub rects: u32,
    /// Meshes served from the template cache.
    pub mesh_cache_hits: u64,
    /// Meshes built from fresh geometry.
    pub mesh_cache_misses: u64,
    /// State/resource/barrier commands that split batches.
    pub barriers: u32,
}

impl BatchStats {
    /// Human-readable one-liner for trace events.
    #[must_use]
    pub fn describe(self) -> String {
        format!(
            "draws={} batches={} tris={} screen_tris={} rects={} mesh_hits={} mesh_misses={} barriers={}",
            self.submitted_draws,
            self.batches,
            self.triangles,
            self.screen_triangles,
            self.rects,
            self.mesh_cache_hits,
            self.mesh_cache_misses,
            self.barriers,
        )
    }
}

/// Compatibility key of a `DrawTriangles` command for batch merging: the
/// packed material and the raw texture handle (`None` = untextured).
/// Two draws may merge only when their keys are equal; the device resolves
/// stale texture handles to `None` before keying, so this pure form keys on
/// the submitted raw value.
#[must_use]
pub const fn draw_key(material: u32, texture: Option<u64>) -> (u32, Option<u64>) {
    (material, texture)
}

/// Predict the batching of `commands` (see module docs) without a device.
/// Present tokens are batch markers and do not split runs.
#[must_use]
pub fn plan_batches(commands: &[D3DCommand]) -> BatchStats {
    let mut stats = BatchStats::default();
    let mut open_key: Option<(u32, Option<u64>)> = None;
    for command in commands {
        match command {
            D3DCommand::DrawTriangles {
                indices,
                material,
                texture,
                ..
            } => {
                stats.submitted_draws += 1;
                stats.triangles += (indices.len() / 3) as u32;
                let key = draw_key(*material, *texture);
                if open_key != Some(key) {
                    stats.batches += 1;
                    open_key = Some(key);
                }
            }
            D3DCommand::DrawTransformed { indices, .. } => {
                stats.screen_triangles += (indices.len() / 3) as u32;
                stats.barriers += 1;
                open_key = None;
            }
            D3DCommand::Clear { .. } => {
                stats.barriers += 1;
                open_key = None;
            }
            D3DCommand::DrawRect { .. } => {
                stats.rects += 1;
                open_key = None;
            }
            D3DCommand::Present => {}
            _ => {
                // State / resource / barrier commands split runs.
                stats.barriers += 1;
                open_key = None;
            }
        }
    }
    stats
}

/// FNV-1a (64-bit) fingerprint of a vertex/index payload. Cache hits are
/// always verified by exact payload equality, so a fingerprint collision
/// degrades to a miss, never to wrong geometry.
#[must_use]
pub fn geometry_fingerprint(vertices: &[Vertex], indices: &[u32]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix_u32 = |word: u32| {
        for byte in word.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    mix_u32(vertices.len() as u32);
    mix_u32(indices.len() as u32);
    for v in vertices {
        mix_u32(v.position.x.to_bits());
        mix_u32(v.position.y.to_bits());
        mix_u32(v.position.z.to_bits());
        mix_u32(v.normal.x.to_bits());
        mix_u32(v.normal.y.to_bits());
        mix_u32(v.normal.z.to_bits());
        mix_u32(v.uv.x.to_bits());
        mix_u32(v.uv.y.to_bits());
        mix_u32(v.color.to_u32());
    }
    for &index in indices {
        mix_u32(index);
    }
    hash
}

/// Cumulative mesh-template cache counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MeshCacheStats {
    /// Lookups served by a cached template.
    pub hits: u64,
    /// Lookups that built (and then cached) a fresh mesh.
    pub misses: u64,
    /// Templates dropped to stay within the cache bounds.
    pub evictions: u64,
    /// Templates currently stored.
    pub entries: usize,
    /// Total vertices across stored templates.
    pub cached_vertices: usize,
}

#[derive(Debug)]
struct Template {
    fingerprint: u64,
    mesh: Mesh,
}

/// Bounded cache of previously built meshes (see module docs). Templates
/// are evicted oldest-first; payloads larger than `max_vertices` per entry
/// or beyond the total vertex budget are not cached at all.
#[derive(Debug)]
pub struct MeshTemplateCache {
    templates: Vec<Template>,
    max_entries: usize,
    max_total_vertices: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl Default for MeshTemplateCache {
    fn default() -> Self {
        Self::new(32, 65_536)
    }
}

impl MeshTemplateCache {
    /// Create a cache holding at most `max_entries` templates and
    /// `max_total_vertices` vertices in total.
    #[must_use]
    pub fn new(max_entries: usize, max_total_vertices: usize) -> Self {
        Self {
            templates: Vec::new(),
            max_entries: max_entries.max(1),
            max_total_vertices,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// Return the mesh for this payload: a clone of the cached template on
    /// an exact hit (bounds included, nothing rebuilt), otherwise a fresh
    /// [`Mesh`] which is inserted into the cache when it fits.
    /// The returned flag reports the hit.
    #[allow(clippy::cast_possible_truncation)]
    pub fn mesh_for(&mut self, vertices: Vec<Vertex>, indices: Vec<u32>) -> (Mesh, bool) {
        let fingerprint = geometry_fingerprint(&vertices, &indices);
        if let Some(template) = self.templates.iter().find(|t| t.fingerprint == fingerprint) {
            if template.mesh.vertices == vertices && template.mesh.indices == indices {
                self.hits = self.hits.wrapping_add(1);
                return (template.mesh.clone(), true);
            }
            // Fingerprint collision with different payload: treat as miss
            // and replace the stale template below by rebuilding.
        }
        self.misses = self.misses.wrapping_add(1);
        let mesh = Mesh::new(vertices, indices);
        self.insert(fingerprint, mesh.clone());
        (mesh, false)
    }

    fn insert(&mut self, fingerprint: u64, mesh: Mesh) {
        if mesh.vertices.len() > self.max_total_vertices {
            return;
        }
        // Replace a colliding fingerprint, then evict oldest-first until
        // both bounds hold.
        if let Some(pos) = self
            .templates
            .iter()
            .position(|t| t.fingerprint == fingerprint)
        {
            self.templates.remove(pos);
        }
        while self.templates.len() >= self.max_entries
            || self.cached_vertices() + mesh.vertices.len() > self.max_total_vertices
        {
            if self.templates.is_empty() {
                break;
            }
            self.templates.remove(0);
            self.evictions = self.evictions.wrapping_add(1);
        }
        if self.cached_vertices() + mesh.vertices.len() <= self.max_total_vertices {
            self.templates.push(Template { fingerprint, mesh });
        }
    }

    fn cached_vertices(&self) -> usize {
        self.templates.iter().map(|t| t.mesh.vertices.len()).sum()
    }

    /// Cumulative counters.
    #[must_use]
    pub fn stats(&self) -> MeshCacheStats {
        MeshCacheStats {
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            entries: self.templates.len(),
            cached_vertices: self.cached_vertices(),
        }
    }

    /// Drop all templates (counters are kept).
    pub fn clear(&mut self) {
        self.templates.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_core::{Rgba8, Vec2, Vec3};

    fn vertex(x: f32) -> Vertex {
        Vertex::new(
            Vec3::new(x, 0.0, 0.0),
            Vec3::new(0.0, 0.0, 1.0),
            Vec2::new(0.0, 0.0),
            Rgba8::WHITE,
        )
    }

    fn tri(material: u32, texture: Option<u64>, x: f32) -> D3DCommand {
        D3DCommand::DrawTriangles {
            vertices: vec![vertex(x), vertex(x + 1.0), vertex(x + 2.0)],
            indices: vec![0, 1, 2],
            material,
            texture,
        }
    }

    #[test]
    fn plan_merges_only_consecutive_compatible_draws() {
        let commands = vec![
            tri(1, None, 0.0),
            tri(1, None, 3.0),
            tri(2, None, 6.0),
            D3DCommand::Clear {
                color: Rgba8::BLACK,
            },
            tri(1, None, 9.0),
            D3DCommand::Present,
            tri(1, Some(7), 12.0),
        ];
        let plan = plan_batches(&commands);
        assert_eq!(plan.submitted_draws, 5);
        assert_eq!(plan.batches, 4, "same-key runs merge, barriers split");
        assert_eq!(plan.triangles, 5);
        assert_eq!(plan.barriers, 1);
    }

    #[test]
    fn mesh_cache_hits_on_identical_payload_only() {
        let mut cache = MeshTemplateCache::new(4, 1024);
        let (m1, hit1) = cache.mesh_for(vec![vertex(0.0), vertex(1.0)], vec![0, 1, 0]);
        let (m2, hit2) = cache.mesh_for(vec![vertex(0.0), vertex(1.0)], vec![0, 1, 0]);
        let (_, hit3) = cache.mesh_for(vec![vertex(9.0), vertex(1.0)], vec![0, 1, 0]);
        assert!(!hit1 && hit2 && !hit3);
        assert_eq!(m1, m2);
        let stats = cache.stats();
        assert_eq!((stats.hits, stats.misses), (1, 2));
    }

    #[test]
    fn mesh_cache_evicts_oldest_and_respects_vertex_budget() {
        let mut cache = MeshTemplateCache::new(2, 3);
        cache.mesh_for(vec![vertex(0.0), vertex(1.0)], vec![0, 1, 0]);
        cache.mesh_for(vec![vertex(2.0)], vec![0, 0, 0]);
        // Third distinct payload (2 verts): entry bound (2) and vertex
        // budget (3) both force eviction of the oldest template.
        cache.mesh_for(vec![vertex(3.0), vertex(4.0)], vec![0, 1, 0]);
        let stats = cache.stats();
        assert_eq!(stats.entries, 2, "oldest evicted, newest two retained");
        assert!(stats.evictions >= 1);
        assert_eq!(stats.cached_vertices, 3);
    }

    #[test]
    fn fingerprint_is_stable_and_content_sensitive() {
        let a = vec![vertex(1.0)];
        let b = vec![vertex(2.0)];
        assert_eq!(
            geometry_fingerprint(&a, &[0]),
            geometry_fingerprint(&a, &[0])
        );
        assert_ne!(
            geometry_fingerprint(&a, &[0]),
            geometry_fingerprint(&b, &[0])
        );
    }
}
