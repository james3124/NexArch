//! `gfx-3d` — the scene graph and geometry stage of the CPU renderer.
//!
//! This crate owns:
//!
//! * [`Vertex`] / [`Mesh`] and the procedural primitives `cube`, `plane` and
//!   `sphere` (indexed, outward normals, full UVs, cached AABB),
//! * [`Instance`] and [`Scene`] (a generational mesh arena plus a flat
//!   instance list and the lighting settings),
//! * [`Camera`] (right-handed look-at + perspective, six normalized frustum
//!   planes),
//! * [`build_triangles`], which frustum-culls instances, transforms vertices,
//!   clips against the near plane, projects into 16.8 screen space,
//!   backface-culls and emits [`gfx_raster::TriRec`] records for the binner.
//!
//! The stage is deliberately allocation-free after warm-up: the only scratch
//! is a per-thread [`Pipeline`] that reuses its buffers across frames, and the
//! caller owns the output `Vec<TriRec>`.
//!
//! # Screen and depth conventions
//!
//! Screen space is `i32` 16.8 fixed point with the origin at the top-left of
//! the viewport and `y` growing downward. `Vtx::z` carries `1/w` (larger is
//! nearer), matching `gfx-raster`'s depth test, and `depth_key` is
//! `255 - clamp(1/w, 0, 1) * 255` so that ascending `depth_key` is
//! front-to-back. Front faces have positive signed screen area; see
//! [`crate::mesh`] for the winding convention.

#![forbid(unsafe_op_in_unsafe_fn)]
#![allow(clippy::module_name_repetitions)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::cast_precision_loss)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::many_single_char_names)]
#![allow(clippy::similar_names)]
#![allow(clippy::float_cmp)]

pub mod camera;
pub mod mesh;
pub mod pipeline;
pub mod scene;

pub use camera::Camera;
pub use mesh::{Mesh, Vertex};
pub use pipeline::{Pipeline, build_triangles};
pub use scene::{FrameParams, Instance, RenderStats, Scene};
