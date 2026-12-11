//! Android platform layer for cpu-gfx.
//!
//! This crate is only meaningful on `target_os = "android"`: it implements
//! [`gfx_core::Surface`] over `ANativeWindow`, owns the render thread, and
//! exposes the JNI entry points used by `dev.cpugfx.GfxView`.
//!
//! On every other target the crate compiles to an empty library, so
//! `cargo check --workspace` on the host still works without an NDK.
#![cfg(target_os = "android")]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_possible_wrap)]
#![allow(clippy::cast_precision_loss)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::missing_safety_doc)]
#![allow(clippy::module_name_repetitions)]
#![allow(clippy::must_use_candidate)]

mod bridge;
pub mod ffi;
mod session;
pub mod surface;

pub use surface::AndroidSurface;
