//! Scene container: mesh arena, instances, and lighting.

use gfx_core::{Handle, HandleArena, Mat4, Rect, Tier};
use gfx_shade::{Lighting, MaterialKey, Variant};
use gfx_tex::Texture;

use crate::mesh::Mesh;

/// One drawable: a mesh handle, a model transform, a material and an optional
/// texture.
#[derive(Clone, Copy, Debug)]
pub struct Instance {
    pub mesh: Handle<Mesh>,
    pub transform: Mat4,
    pub material: MaterialKey,
    pub texture: Option<Handle<Texture>>,
}

impl Instance {
    /// An unlit, untextured instance with an identity-to-`transform` model
    /// matrix.
    #[must_use]
    pub fn new(mesh: Handle<Mesh>, transform: Mat4) -> Self {
        Self {
            mesh,
            transform,
            material: MaterialKey::new(Variant::Unlit, 0),
            texture: None,
        }
    }

    #[must_use]
    pub fn with_material(mut self, material: MaterialKey) -> Self {
        self.material = material;
        self
    }

    #[must_use]
    pub fn with_texture(mut self, texture: Option<Handle<Texture>>) -> Self {
        self.texture = texture;
        self
    }
}

/// A scene: the meshes it owns, the instances that reference them, and the
/// lighting used by the shading layer.
#[derive(Default)]
pub struct Scene {
    pub meshes: HandleArena<Mesh>,
    pub instances: Vec<Instance>,
    pub lighting: Lighting,
}

impl Scene {
    #[must_use]
    pub fn new() -> Self {
        Self {
            meshes: HandleArena::new(),
            instances: Vec::new(),
            lighting: Lighting::default(),
        }
    }

    pub fn add_mesh(&mut self, mesh: Mesh) -> Handle<Mesh> {
        self.meshes.insert(mesh)
    }

    pub fn add_instance(&mut self, inst: Instance) {
        self.instances.push(inst);
    }

    /// Remove every instance (meshes are kept).
    pub fn clear_instances(&mut self) {
        self.instances.clear();
    }

    /// Remove every mesh and instance.
    pub fn clear(&mut self) {
        self.meshes.clear();
        self.instances.clear();
    }
}

/// Everything the 3D pipeline needs that is not the scene or camera.
#[derive(Clone, Copy, Debug)]
pub struct FrameParams {
    /// Target rectangle in framebuffer pixels. If empty, `width` x `height`
    /// at the origin is used.
    pub viewport: Rect,
    pub width: u32,
    pub height: u32,
    pub tier: Tier,
}

impl FrameParams {
    #[must_use]
    pub fn full(width: u32, height: u32, tier: Tier) -> Self {
        Self {
            viewport: Rect::new(0, 0, width as i32, height as i32),
            width,
            height,
            tier,
        }
    }

    /// The viewport actually used for projection: `viewport` when it has area,
    /// otherwise the full `width` x `height` framebuffer.
    #[must_use]
    pub fn viewport_rect(&self) -> Rect {
        if self.viewport.is_empty() {
            Rect::new(0, 0, self.width as i32, self.height as i32)
        } else {
            self.viewport
        }
    }
}

impl Default for FrameParams {
    fn default() -> Self {
        Self::full(1, 1, Tier::default())
    }
}

/// Counters produced by [`crate::build_triangles`].
///
/// * `submitted` — instances examined this frame (including culled ones),
/// * `culled` — instances rejected by the frustum test (or missing/empty),
/// * `tris` — triangles written to the output buffer (capped by the tier).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderStats {
    pub submitted: u32,
    pub culled: u32,
    pub tris: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_core::Vec3;

    #[test]
    fn add_mesh_and_instance() {
        let mut scene = Scene::new();
        let h = scene.add_mesh(Mesh::cube(1.0));
        assert!(scene.meshes.contains(h));
        scene.add_instance(Instance::new(
            h,
            Mat4::translation(Vec3::new(1.0, 2.0, 3.0)),
        ));
        assert_eq!(scene.instances.len(), 1);
        assert_eq!(scene.instances[0].mesh, h);
        assert_eq!(scene.instances[0].texture, None);
        assert_eq!(
            scene.instances[0].material,
            MaterialKey::new(Variant::Unlit, 0)
        );
    }

    #[test]
    fn viewport_falls_back_to_framebuffer() {
        let mut p = FrameParams::full(640, 480, Tier::Q2);
        assert_eq!(p.viewport_rect(), Rect::new(0, 0, 640, 480));
        p.viewport = Rect::EMPTY;
        assert_eq!(p.viewport_rect(), Rect::new(0, 0, 640, 480));
        p.viewport = Rect::new(10, 20, 100, 50);
        assert_eq!(p.viewport_rect(), Rect::new(10, 20, 100, 50));
    }
}
