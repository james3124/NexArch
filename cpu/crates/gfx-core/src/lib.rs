//! `gfx-core` — foundational types shared by every crate in the engine.
//!
//! This crate deliberately has no dependencies. It defines the vocabulary of
//! the engine: math, fixed point, color, generational handles, errors,
//! configuration and quality tiers, timing/telemetry, the platform surface
//! contract, and the lock-free input ring.
//!
//! Dependency direction is strictly downward; nothing here may know about
//! rasterization, Android, or any GPU API.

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

pub mod color;
pub mod config;
pub mod error;
pub mod fixed;
pub mod handle;
pub mod input;
pub mod math;
pub mod surface;
pub mod time;

pub use color::Rgba8;
pub use config::{
    AaMode, Budget, Config, LightingMode, SurfaceFormat, ThreadPolicy, Tier, TierParams,
};
pub use error::{GfxError, Result};
pub use handle::{Handle, HandleArena};
pub use input::{InputEvent, InputRing};
pub use math::{Aabb, Mat4, Rect, Vec2, Vec3, Vec4};
pub use surface::{Surface, SurfaceBuffer};
pub use time::{Clock, Ewma, Stats};

/// Engine version, taken from the crate manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default tile edge length in pixels. 32 keeps a color+depth+coverage tile
/// plus a bin slice inside a 32 KiB L1d (see ARCHITECTURE §19).
pub const TILE_SIZE: u32 = 32;

/// Fixed-point fractional bits used by the rasterizer (16.8).
pub const FIXED_FRAC_BITS: u32 = 8;
