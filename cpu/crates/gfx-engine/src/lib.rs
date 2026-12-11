//! `gfx-engine` — the orchestration layer that turns a `Surface`, a `Scene`,
//! and a `DisplayList` into frames. It owns the worker pool, texture cache,
//! binner, 2D renderer, governor, and telemetry, and implements the
//! damage-tracked, zero-copy-when-possible present path from ARCHITECTURE §12.

pub mod device;
pub mod frame;
pub mod governor;
pub mod target;

pub use device::{Device, FrameCounters};
pub use frame::Frame;
pub use governor::{Governor, ThermalStatus};
