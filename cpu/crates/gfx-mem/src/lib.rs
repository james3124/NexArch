//! `gfx-mem` — the memory subsystem: frame arenas, slab pools, lock-free SPSC
//! rings, RSS/swap telemetry, the byte budget, read-only file mappings and the
//! demand-paged `.pak` residency cache.
//!
//! The governing rule (see `docs/ARCHITECTURE.md` §6) is that the frame path
//! never allocates: arenas and pools are sized once, then only reused.

pub mod accounting;
pub mod arena;
pub mod budget;
pub mod ring;
pub mod slab;
pub mod telemetry;

#[cfg(unix)]
pub mod mmap;
#[cfg(unix)]
pub mod pak;

mod sys;

pub use accounting::{AllocClass, ByteAccounting};
pub use arena::Arena;
pub use budget::{BudgetTracker, Pressure};
#[cfg(unix)]
pub use mmap::MmapRegion;
#[cfg(unix)]
pub use pak::{PAK_PAGE_SIZE, Pak};
pub use ring::RingBuffer;
pub use slab::SlabPool;
pub use telemetry::{RssSampler, SwapDelta, SwapGuard};
