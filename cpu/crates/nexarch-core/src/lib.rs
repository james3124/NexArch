//! `nexarch-core` — session orchestration for the NexArch execution layer.
//!
//! It does not implement translation, Windows compatibility, loading or
//! rendering; it composes those modules into one guest session and owns the
//! frame loop and the API-thunk boundary between guest code and `Win32`.

#![forbid(unsafe_op_in_unsafe_fn)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::must_use_candidate)]

mod memory;
mod session;

pub use memory::CoreMemory;
pub use session::{NexArch, RunResult, SessionConfig};

/// Structured compatibility diagnostic (Phase 10): symbol, module,
/// enum, guest address and nearest supported alternative. See
/// `nexarch_windows::glcompat::StructuredDiagnostic`.
pub use nexarch_windows::glcompat::StructuredDiagnostic as NexDiagnostic;
