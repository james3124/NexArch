//! Camera: view/projection matrices and a six-plane view frustum.

use std::f32::consts::PI;

use gfx_core::{Mat4, Vec3, Vec4};

const DEFAULT_FOV_Y: f32 = 60.0 * PI / 180.0;

/// A right-handed perspective camera.
///
/// `frustum` holds six normalized planes (`a*x + b*y + c*z + d >= 0` is
/// inside) in the order left, right, bottom, top, near, far.
#[derive(Clone, Copy, Debug)]
pub struct Camera {
    pub position: Vec3,
    pub target: Vec3,
    pub up: Vec3,
    pub fov_y: f32,
    pub near: f32,
    pub far: f32,
    pub view: Mat4,
    pub proj: Mat4,
    pub view_proj: Mat4,
    pub frustum: [Vec4; 6],
}

impl Camera {
    #[must_use]
    pub fn new(position: Vec3, target: Vec3, up: Vec3, fov_y: f32, near: f32, far: f32) -> Self {
        let mut camera = Self {
            position,
            target,
            up,
            fov_y,
            near,
            far,
            view: Mat4::IDENTITY,
            proj: Mat4::IDENTITY,
            view_proj: Mat4::IDENTITY,
            frustum: [Vec4::ZERO; 6],
        };
        camera.update(1.0);
        camera
    }

    /// Rebuild `view`, `proj`, `view_proj` and the frustum for `aspect`.
    ///
    /// Non-finite or non-positive inputs fall back to safe defaults instead of
    /// producing a NaN matrix.
    pub fn update(&mut self, aspect: f32) {
        let aspect = if aspect.is_finite() && aspect > 1e-4 {
            aspect
        } else {
            1.0
        };
        let near = self.near_plane();
        let far = if self.far.is_finite() && self.far > near {
            self.far
        } else {
            near * 1000.0
        };
        let fov = if self.fov_y.is_finite() && self.fov_y > 1e-4 && self.fov_y < PI - 1e-4 {
            self.fov_y
        } else {
            DEFAULT_FOV_Y
        };
        self.view = Mat4::look_at(self.position, self.target, self.up);
        self.proj = Mat4::perspective(fov, aspect, near, far);
        self.view_proj = self.proj.mul_mat(self.view);
        self.frustum_planes();
    }

    /// The near distance actually used for projection and clipping. Always
    /// finite and strictly positive.
    #[must_use]
    pub fn near_plane(&self) -> f32 {
        if self.near.is_finite() && self.near > 0.0 {
            self.near
        } else {
            1e-3
        }
    }

    /// Extract the six frustum planes from `view_proj` and normalize them.
    pub fn frustum_planes(&mut self) {
        let m = self.view_proj;
        // Rows of the column-major matrix.
        let r0 = Vec4::new(m.cols[0].x, m.cols[1].x, m.cols[2].x, m.cols[3].x);
        let r1 = Vec4::new(m.cols[0].y, m.cols[1].y, m.cols[2].y, m.cols[3].y);
        let r2 = Vec4::new(m.cols[0].z, m.cols[1].z, m.cols[2].z, m.cols[3].z);
        let r3 = Vec4::new(m.cols[0].w, m.cols[1].w, m.cols[2].w, m.cols[3].w);
        let planes = [r3 + r0, r3 - r0, r3 + r1, r3 - r1, r3 + r2, r3 - r2];
        for (slot, plane) in self.frustum.iter_mut().zip(planes) {
            *slot = normalize_plane(plane);
        }
    }

    /// Transform a world point into clip space.
    #[must_use]
    pub fn world_to_clip(&self, p: Vec3) -> Vec4 {
        self.view_proj.transform_vec4(p.to_vec4(1.0))
    }

    /// Transform a world point into normalized device coordinates.
    #[must_use]
    pub fn world_to_ndc(&self, p: Vec3) -> Vec3 {
        let c = self.world_to_clip(p);
        if c.w.abs() > 1e-8 {
            Vec3::new(c.x / c.w, c.y / c.w, c.z / c.w)
        } else {
            Vec3::new(c.x, c.y, c.z)
        }
    }

    /// Field of view in radians (sanitized).
    #[must_use]
    pub fn fov_y_radians(&self) -> f32 {
        if self.fov_y.is_finite() && self.fov_y > 1e-4 && self.fov_y < PI - 1e-4 {
            self.fov_y
        } else {
            DEFAULT_FOV_Y
        }
    }
}

fn normalize_plane(p: Vec4) -> Vec4 {
    let len = (p.x * p.x + p.y * p.y + p.z * p.z).sqrt();
    if len > 1e-8 { p / len } else { p }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera_at_origin() -> Camera {
        Camera::new(
            Vec3::ZERO,
            Vec3::new(0.0, 0.0, -1.0),
            Vec3::new(0.0, 1.0, 0.0),
            DEFAULT_FOV_Y,
            0.1,
            100.0,
        )
    }

    #[test]
    fn target_maps_to_ndc_center() {
        let cam = camera_at_origin();
        let ndc = cam.world_to_ndc(Vec3::new(0.0, 0.0, -10.0));
        assert!(ndc.x.abs() < 1e-5, "x = {}", ndc.x);
        assert!(ndc.y.abs() < 1e-5, "y = {}", ndc.y);
        assert!(ndc.z > -1.0 && ndc.z < 1.0, "z = {}", ndc.z);
    }

    #[test]
    fn point_in_front_has_positive_w() {
        let cam = camera_at_origin();
        let clip = cam.world_to_clip(Vec3::new(0.0, 0.0, -5.0));
        assert!((clip.w - 5.0).abs() < 1e-4, "w = {}", clip.w);
    }

    #[test]
    fn frustum_planes_are_normalized_and_point_inward() {
        let cam = camera_at_origin();
        for p in cam.frustum {
            let len = (p.x * p.x + p.y * p.y + p.z * p.z).sqrt();
            assert!((len - 1.0).abs() < 1e-4, "plane not normalized: {len}");
        }
        // A point well inside the frustum is on the positive side of every plane.
        let inside = Vec3::new(0.0, 0.0, -10.0);
        for p in cam.frustum {
            let d = p.x * inside.x + p.y * inside.y + p.z * inside.z + p.w;
            assert!(d > 0.0, "inside point rejected by plane {p:?} (d = {d})");
        }
        // A point behind the camera is outside the near plane.
        let behind = Vec3::new(0.0, 0.0, 5.0);
        let any_outside = cam
            .frustum
            .iter()
            .any(|p| p.x * behind.x + p.y * behind.y + p.z * behind.z + p.w < 0.0);
        assert!(any_outside);
    }

    #[test]
    fn degenerate_inputs_do_not_produce_nan() {
        let mut cam = camera_at_origin();
        cam.update(0.0);
        assert!(
            cam.view_proj
                .cols
                .iter()
                .all(|c| c.x.is_finite() && c.w.is_finite())
        );
        cam.near = -1.0;
        cam.far = 0.0;
        cam.update(-5.0);
        assert!(
            cam.view_proj
                .cols
                .iter()
                .all(|c| c.x.is_finite() && c.w.is_finite())
        );
        assert!(cam.near_plane() > 0.0);
    }
}
