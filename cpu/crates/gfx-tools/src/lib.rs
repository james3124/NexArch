//! `gfx-tools` — the host harness for the CPU-only renderer.
//!
//! * [`surface::HeapSurface`] — an off-screen [`gfx_core::Surface`] usable
//!   without a window system,
//! * [`scenes`] — the five reproducible scenes from ARCHITECTURE §17,
//! * [`report`] — percentile math, text and JSON summaries,
//! * [`ppm`] — golden-image files,
//! * [`cook`] — the `.pak` asset cooker.
//!
//! The binaries are `bench`, `golden`, and `cook`; the integration tests drive
//! the same library.

pub mod cook;
pub mod ppm;
pub mod report;
pub mod scenes;
pub mod surface;

pub use cook::{CookReport, Entry, cook_demo, verify_pak};
pub use ppm::{ImageDiff, compare_rgb, read_ppm, write_ppm, write_surface_ppm};
pub use report::{BenchReport, tier_name};
pub use scenes::{Demo, SceneId};
pub use surface::HeapSurface;
